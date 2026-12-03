"""Shared protocol journeys that complete E29 REQ-E2E-03 (cross-file edits,
finding → empty, ordered edits, workspace/diagnostic, cancellation,
directory deletes, no-flicker pull, pass-2 serialization)."""

import asyncio
import pathlib
import shutil
import uuid

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import (
    read_fixture,
    wait_for_uri_diagnostics,
    wait_until,
    wait_until_async,
    workspace_uri,
)

W101 = {"workspace": "diag/w101"}


async def _open(client: LanguageClient, uri: str, text: str, version: int = 1) -> None:
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=version, text=text
            )
        )
    )
    await wait_for_uri_diagnostics(client, uri)


def _insert(uri: str, version: int, line: int, character: int, text: str):
    return types.DidChangeTextDocumentParams(
        text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=version),
        content_changes=[
            types.TextDocumentContentChangePartial(
                range=types.Range(
                    start=types.Position(line=line, character=character),
                    end=types.Position(line=line, character=character),
                ),
                text=text,
            )
        ],
    )


def _codes(client: LanguageClient, uri: str) -> list[str]:
    return [d.code for d in client.diagnostics.get(uri, [])]


async def _pull(client: LanguageClient, uri: str) -> list:
    report = await client.text_document_diagnostic_async(
        types.DocumentDiagnosticParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    return list(report.items)


# ── Cross-file edit: A's edit updates B's diagnostics ─────────────────────────


async def test_edit_in_one_file_updates_diagnostics_of_another(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Renaming `users` in user.py breaks post.py's ForeignKey("users.id");
    post.py (not edited) gets the finding, and loses it again on revert."""
    user_uri = workspace_uri(tmp_path, "models", "user.py")
    post_uri = workspace_uri(tmp_path, "models", "post.py")
    user_text = read_fixture("clean_blog", "models", "user.py")
    await _open(client, user_uri, read_fixture("clean_blog", "models", "user.py"))
    await _open(client, post_uri, read_fixture("clean_blog", "models", "post.py"))
    assert "SQLA-E301" not in _codes(client, post_uri)

    lines = user_text.split("\n")
    line = next(i for i, l in enumerate(lines) if '__tablename__ = "users"' in l)
    col = lines[line].index('"users"') + 1  # inside the quotes, at `users`

    def replace(version: int, old: str, new: str):
        return types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=user_uri, version=version),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=line, character=col),
                        end=types.Position(line=line, character=col + len(old)),
                    ),
                    text=new,
                )
            ],
        )

    client.text_document_did_change(replace(2, "users", "people"))
    await wait_until(lambda: "SQLA-E301" in _codes(client, post_uri), timeout=10.0)

    client.text_document_did_change(replace(3, "people", "users"))
    await wait_until(lambda: "SQLA-E301" not in _codes(client, post_uri), timeout=10.0)


# ── Finding → empty ───────────────────────────────────────────────────────────


@pytest.mark.parametrize("client", [W101], indirect=True)
async def test_fixing_the_code_publishes_an_empty_set_for_that_finding(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "model.py")
    await _open(client, uri, read_fixture("diag", "w101", "model.py"))
    await wait_until(lambda: "SQLA-W101" in _codes(client, uri), timeout=10.0)

    client.text_document_did_change(_insert(uri, 2, 8, 0, '    __tablename__ = "users"\n'))
    await wait_until(
        lambda: uri in client.diagnostics and "SQLA-W101" not in _codes(client, uri),
        timeout=10.0,
    )


# ── Ordered didChange: the final text wins ────────────────────────────────────


@pytest.mark.parametrize("client", [W101], indirect=True)
async def test_two_back_to_back_changes_yield_the_final_text(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Change 2 is expressed against the text after change 1; applied in
    order, the file has the padding comment, `__tablename__`, then two `dup`
    columns, so SQLA-E103 lands on line 10 and SQLA-W101 is gone."""
    uri = workspace_uri(tmp_path, "model.py")
    await _open(client, uri, read_fixture("diag", "w101", "model.py"))

    client.text_document_did_change(_insert(uri, 2, 8, 0, "    # padding\n"))
    client.text_document_did_change(
        _insert(
            uri,
            3,
            9,
            0,
            '    __tablename__ = "users"\n'
            "    dup: Mapped[int] = mapped_column()\n"
            "    dup: Mapped[int] = mapped_column()\n",
        )
    )

    def settled() -> bool:
        ds = client.diagnostics.get(uri, [])
        return any(d.code == "SQLA-E103" for d in ds) and not any(d.code == "SQLA-W101" for d in ds)

    await wait_until(settled, timeout=10.0)
    e103 = next(d for d in client.diagnostics[uri] if d.code == "SQLA-E103")
    assert e103.range.start.line == 10


# ── Rapid edits (pass-2 serialization) end in the right state ────────────────


@pytest.mark.parametrize("client", [W101], indirect=True)
async def test_rapid_edits_end_with_diagnostics_for_the_final_text(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "model.py")
    await _open(client, uri, read_fixture("diag", "w101", "model.py"))
    n = 15
    for i in range(n):
        client.text_document_did_change(_insert(uri, 2 + i, 0, 0, f"# edit {i}\n"))
    # `class User` moved down by n lines; add the table name just below it.
    client.text_document_did_change(
        _insert(uri, 2 + n, 7 + n + 1, 0, '    __tablename__ = "users"\n')
    )

    def settled() -> bool:
        ds = client.diagnostics.get(uri, [])
        h107 = [d for d in ds if d.code == "SQLA-H107"]
        return (
            bool(h107)
            and h107[0].range.start.line == 3 + n  # `class Base` after n inserted lines
            and not any(d.code == "SQLA-W101" for d in ds)
        )

    await wait_until(settled, timeout=15.0)
    # Nothing publishes a stale set afterwards.
    await asyncio.sleep(0.8)
    assert settled()
    assert [d.code for d in await _pull(client, uri)].count("SQLA-H107") == 1


# ── No flicker: pull between an edit and pass 2 returns the settled set ──────


@pytest.mark.parametrize("client", [W101], indirect=True)
async def test_pull_right_after_an_edit_still_returns_the_settled_findings(
    client: LanguageClient, tmp_path: pathlib.Path
):
    uri = workspace_uri(tmp_path, "model.py")
    await _open(client, uri, read_fixture("diag", "w101", "model.py"))
    await wait_until(lambda: "SQLA-W101" in _codes(client, uri), timeout=10.0)

    # An unrelated edit; pass 2 has not necessarily run when the pull arrives.
    client.text_document_did_change(_insert(uri, 2, 0, 0, "# unrelated\n"))
    items = await _pull(client, uri)
    assert any(d.code == "SQLA-W101" for d in items), items


# ── workspace/diagnostic ──────────────────────────────────────────────────────


def _ws_reports(result) -> dict[str, object]:
    return {item.uri: item for item in result.items}


async def _workspace_pull(client: LanguageClient, previous: dict[str, str]):
    return await client.workspace_diagnostic_async(
        types.WorkspaceDiagnosticParams(
            previous_result_ids=[
                types.PreviousResultId(uri=u, value=v) for u, v in previous.items()
            ],
        )
    )


async def test_workspace_diagnostic_reports_unchanged_for_known_result_ids(
    client: LanguageClient, tmp_path: pathlib.Path
):
    expected = {
        workspace_uri(tmp_path, "models", name)
        for name in ("user.py", "post.py", "comment.py", "tag.py")
    } | {
        workspace_uri(tmp_path, "migrations", "versions", name)
        for name in ("a1b2c3d4_initial.py", "b2c3d4e5_add_posts.py")
    }

    async def fetch():
        return _ws_reports(await _workspace_pull(client, {}))

    # The background scan indexes files incrementally. Take `first` only once
    # every expected file is present AND the URI set is unchanged across two
    # consecutive pulls, so the scan has stopped growing.
    previous: set[str] | None = None

    def scan_settled(reports: dict[str, object]) -> bool:
        nonlocal previous
        current = set(reports)
        stable = current == previous
        previous = current
        return expected <= current and stable

    first = await wait_until_async(fetch, scan_settled, timeout=15.0)
    assert all(isinstance(r, types.WorkspaceFullDocumentDiagnosticReport) for r in first.values())
    ids = {u: r.result_id for u, r in first.items()}
    assert all(ids.values())

    second = _ws_reports(await _workspace_pull(client, ids))
    assert set(second) == set(first)
    assert all(
        isinstance(r, types.WorkspaceUnchangedDocumentDiagnosticReport) for r in second.values()
    )
    assert {u: r.result_id for u, r in second.items()} == ids

    # Break one file: only that report is full again.
    post_uri = workspace_uri(tmp_path, "models", "post.py")
    text = read_fixture("clean_blog", "models", "post.py")
    await _open(client, post_uri, text)
    lines = text.split("\n")
    line = next(i for i, l in enumerate(lines) if 'ForeignKey("users.id")' in l)
    col = lines[line].index('"users.id"') + 1
    client.text_document_did_change(_insert(uri=post_uri, version=2, line=line, character=col, text="x"))
    await wait_until(lambda: "SQLA-E301" in _codes(client, post_uri), timeout=10.0)
    third = _ws_reports(await _workspace_pull(client, ids))
    assert isinstance(third[post_uri], types.WorkspaceFullDocumentDiagnosticReport)
    assert any(d.code == "SQLA-E301" for d in third[post_uri].items)
    assert all(
        isinstance(r, types.WorkspaceUnchangedDocumentDiagnosticReport)
        for u, r in third.items()
        if u != post_uri
    )


# ── $/cancelRequest on an in-flight request ───────────────────────────────────


async def test_cancelling_an_in_flight_request_answers_promptly(
    client: LanguageClient,
):
    """A cancelled request resolves (result or RequestCancelled) without
    hanging, and the server keeps serving afterwards."""
    msg_id = str(uuid.uuid4())
    future = client.protocol.send_request_async(
        types.WORKSPACE_SYMBOL,
        types.WorkspaceSymbolParams(query="U"),
        msg_id=msg_id,
    )
    client.cancel_request(types.CancelParams(id=msg_id))
    try:
        await asyncio.wait_for(future, timeout=5.0)
    except asyncio.TimeoutError:
        raise
    except Exception as exc:  # RequestCancelled surfaces as a JSON-RPC error
        assert "cancel" in str(exc).lower() or "-32800" in str(exc), exc

    symbols = await asyncio.wait_for(
        client.workspace_symbol_async(types.WorkspaceSymbolParams(query="User")), timeout=5.0
    )
    assert symbols is not None


# ── Directory delete purges everything beneath it ─────────────────────────────


async def _indexed_uris(client: LanguageClient) -> set[str]:
    return set(_ws_reports(await _workspace_pull(client, {})))


def _under(uris: set[str], directory: pathlib.Path) -> set[str]:
    prefix = directory.as_uri() + "/"
    return {u for u in uris if u.startswith(prefix)}


async def _wait_indexed(client: LanguageClient, models_dir: pathlib.Path) -> None:
    await wait_until_async(
        lambda: _indexed_uris(client),
        lambda uris: len(_under(uris, models_dir)) >= 4,
        timeout=15.0,
    )


async def _wait_purged(client: LanguageClient, models_dir: pathlib.Path) -> None:
    await wait_until_async(
        lambda: _indexed_uris(client),
        lambda uris: not _under(uris, models_dir),
        timeout=15.0,
    )


async def test_deleting_a_directory_purges_the_files_beneath_it(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Native-watcher path: removing `models/` from disk drops every file
    indexed from it (no per-file events are required); migrations stay."""
    models_dir = tmp_path / "workspace" / "models"
    await _wait_indexed(client, models_dir)
    shutil.rmtree(models_dir)
    await _wait_purged(client, models_dir)
    assert any("versions" in u for u in await _indexed_uris(client))


async def test_did_change_watched_files_delete_of_a_directory_uri_purges_it(
    client: LanguageClient, tmp_path: pathlib.Path
):
    """Client-driven path: a Deleted event for a directory URI purges the
    indexed files beneath it."""
    models_dir = tmp_path / "workspace" / "models"
    await _wait_indexed(client, models_dir)
    shutil.rmtree(models_dir)
    client.workspace_did_change_watched_files(
        types.DidChangeWatchedFilesParams(
            changes=[
                types.FileEvent(uri=models_dir.as_uri(), type=types.FileChangeType.Deleted)
            ]
        )
    )
    await _wait_purged(client, models_dir)
