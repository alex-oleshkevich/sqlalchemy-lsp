"""Protocol-conformance journey tests (REQ-E2E-03).

These six journeys are inherited by every feature — they validate the
server's conduct independently of any diagnostic rule.  See
specs/foundations/E29-e2e-testing.md §5 for the full requirement text.
"""

import asyncio
import pathlib
import shutil

import pytest
import pytest_lsp
from lsprotocol import types
from pytest_lsp import ClientServerConfig, LanguageClient

from conftest import (
    _FIXTURES_DIR,
    _SERVER_BIN,
    _capabilities,
    read_fixture,
    wait_for_uri_diagnostics,
    wait_until,
    workspace_uri,
)


def _pub_future(client: LanguageClient):
    """Register a publishDiagnostics future synchronously so it catches the
    notification even if the server responds before we await."""
    return client.protocol.wait_for_notification_async(
        types.TEXT_DOCUMENT_PUBLISH_DIAGNOSTICS
    )


# ── E2E-01: open → publish ────────────────────────────────────────────────────

async def test_open_known_model_publishes_diagnostics(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """A newly opened SA model file always receives a publishDiagnostics
    notification, even when there are zero findings (REQ-ARCH-11).

    This is the canonical "Pass 1 ran" signal that every scenario waits on.
    """
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")

    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )

    await wait_for_uri_diagnostics(client, uri)
    assert len(client.diagnostics[uri]) == 0


async def test_open_migration_file_publishes_diagnostics(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """An Alembic migration file also triggers a publish on open."""
    uri = workspace_uri(tmp_path, "migrations", "versions", "a1b2c3d4_initial.py")
    text = read_fixture("clean_blog", "migrations", "versions", "a1b2c3d4_initial.py")

    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )

    await wait_for_uri_diagnostics(client, uri)
    assert len(client.diagnostics[uri]) == 0


# ── E2E-02: relink → empty publish ───────────────────────────────────────────

async def test_did_change_triggers_new_publish(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """An edit to an open file triggers a new publishDiagnostics notification
    (REQ-ARCH-11).  When the edit removes all findings, the publish is
    explicitly empty so the editor clears stale squiggles.
    """
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")

    # Open the file, wait for the initial publish for this URI specifically.
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)

    # Make an incremental change (append a comment) and wait for the next publish.
    future = _pub_future(client)
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=2),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=0, character=0),
                        end=types.Position(line=0, character=0),
                    ),
                    text="# edited\n",
                )
            ],
        )
    )
    await asyncio.wait_for(future, timeout=5.0)

    # The file is still clean after the edit.
    assert len(client.diagnostics[uri]) == 0


# ── E2E-03: ordered didChange ─────────────────────────────────────────────────

async def test_two_consecutive_changes_are_applied_in_order(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Two rapid didChange notifications for the same URI are serialized by the
    server's per-URI mutex (REQ-ARCH-09).  The server must not crash or
    deadlock, and the diagnostics it publishes reflect the latest edit.
    """
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")

    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)

    # Fire two changes back-to-back without waiting between them.
    future = _pub_future(client)
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=2),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=0, character=0),
                        end=types.Position(line=0, character=0),
                    ),
                    text="# first\n",
                )
            ],
        )
    )
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=3),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=0, character=0),
                        end=types.Position(line=0, character=0),
                    ),
                    text="# second\n",
                )
            ],
        )
    )

    # At least one publish must arrive for the final document.
    await asyncio.wait_for(future, timeout=5.0)
    assert len(client.diagnostics[uri]) == 0


# ── E2E-04: cancel request ────────────────────────────────────────────────────

async def test_cancel_request_does_not_crash_server(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """$/cancelRequest for an unknown or already-resolved request must not
    crash or hang the server.
    """
    # Send a cancel for a request ID that was never sent — the server must
    # ignore it gracefully.
    client.cancel_request(types.CancelParams(id=99999))

    # Confirm the server is still alive by making a real request.
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


# ── E2E-05: external write → re-index ────────────────────────────────────────

@pytest.mark.parametrize("client", [{"workspace": "diag/e301"}], indirect=True)
async def test_external_write_triggers_reindex(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """A file modified on disk outside the editor is re-indexed through the
    native watcher (the test client does not offer dynamic watcher
    registration, so the server falls back to `notify`) — REQ-ARCH-14.
    """
    path = tmp_path / "workspace" / "model.py"
    uri = path.as_uri()
    await wait_until(
        lambda: any(d.code == "SQLA-E301" for d in client.diagnostics.get(uri, [])),
        timeout=15.0,
    )
    # Fix the broken foreign key behind the editor's back.
    path.write_text(path.read_text().replace('ForeignKey("user.id")', 'ForeignKey("users.id")'))
    await wait_until(
        lambda: uri in client.diagnostics
        and not any(d.code == "SQLA-E301" for d in client.diagnostics[uri]),
        timeout=15.0,
    )


# ── E2E-06: non-blocking initialize ──────────────────────────────────────────

async def test_initialize_returns_immediately(
    client: LanguageClient,
):
    """initialize must return the server's capabilities without waiting for
    the workspace scan to complete (REQ-ARCH-12).

    Verified by the fact that the fixture completed initialize_session()
    synchronously — if the server had blocked on a full scan the fixture
    setup timeout would have fired.
    """
    result = client.capabilities
    assert result is not None
    # Server advertises INCREMENTAL text sync and pull diagnostics.
    assert result.text_document is not None


# ── E2E-07: pull diagnostics ─────────────────────────────────────────────────

async def test_pull_diagnostics_returns_full_report(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """textDocument/diagnostic (pull model, LSP 3.17) must return a full
    report for a known URI (REQ-ARCH-11).
    """
    uri = workspace_uri(tmp_path, "models", "user.py")
    text = read_fixture("clean_blog", "models", "user.py")

    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=1, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)

    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
        )
    )
    assert isinstance(report, types.RelatedFullDocumentDiagnosticReport)
    assert len(report.items) == 0


# ── E2E-08: initialize advertises expected capabilities ──────────────────────

async def test_initialize_result_capabilities(client: LanguageClient):
    """The InitializeResult advertises exactly the surface the editors rely on
    (REQ-ARCH-15, F15 REQ-EDIT-03, F03 REQ-CMP-16)."""
    caps = client.init_result.capabilities

    sync = caps.text_document_sync
    assert sync.open_close is True
    assert sync.change == types.TextDocumentSyncKind.Incremental

    diag = caps.diagnostic_provider
    assert diag.workspace_diagnostics is True
    assert diag.inter_file_dependencies is True
    assert diag.identifier

    assert set(caps.completion_provider.trigger_characters) >= {".", '"', "'", "(", ","}
    sig = caps.signature_help_provider
    assert set(sig.trigger_characters) >= {"(", ","}
    assert ")" in (sig.retrigger_characters or [])

    ca = caps.code_action_provider
    assert ca.resolve_provider is True
    kinds = {str(k) for k in ca.code_action_kinds}
    assert {"quickfix", "refactor", "source.fixAll.sqlalchemy"} <= kinds

    assert caps.inlay_hint_provider
    assert caps.hover_provider
    assert caps.definition_provider
    assert caps.references_provider
    assert caps.workspace_symbol_provider
    assert caps.rename_provider.prepare_provider is True
    assert caps.code_lens_provider.resolve_provider is True
    assert caps.document_link_provider is not None
    assert set(caps.execute_command_provider.commands) >= {
        "sqlalchemy.showSchema",
        "sqlalchemy.showMigrationGraph",
    }
    assert caps.workspace.workspace_folders.supported is True
    assert caps.document_highlight_provider
    assert caps.selection_range_provider
    # Opt-in only: VS Code asks a single provider for these, so a default-on
    # companion server would replace the Python LSP's answer.
    assert caps.semantic_tokens_provider is None
    assert caps.type_hierarchy_provider is None


@pytest_lsp.fixture(
    config=ClientServerConfig(server_command=[str(_SERVER_BIN), "lsp"]),
)
async def opt_in_client(lsp_client: LanguageClient, tmp_path: pathlib.Path):
    """A session initialized with every opt-in feature enabled through
    ``initializationOptions``; the InitializeResult is kept on
    ``client.init_result``."""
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


async def test_initialize_advertises_opt_in_features(opt_in_client: LanguageClient):
    """``initializationOptions`` ``semanticTokens`` / ``typeHierarchy`` turn on
    the semantic-token and type-hierarchy providers."""
    caps = opt_in_client.init_result.capabilities

    tokens = caps.semantic_tokens_provider
    assert tokens is not None
    assert tokens.full is True
    assert list(tokens.legend.token_types) == [
        "class",
        "type",
        "property",
        "variable",
        "enumMember",
    ]
    assert caps.type_hierarchy_provider is True
    assert caps.document_highlight_provider
    assert caps.selection_range_provider
