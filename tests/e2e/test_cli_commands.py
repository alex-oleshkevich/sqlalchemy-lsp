"""`sqlalchemy-lsp` subcommands other than `check` (F14 REQ-CLI-01/11/12) and the
`workspace/executeCommand` schema commands (F12 REQ-SCHEMA-03/06/11)."""

import json
import pathlib
import subprocess

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import _FIXTURES_DIR, _SERVER_BIN, wait_until_async

CLEAN_BLOG = _FIXTURES_DIR / "clean_blog"
DIAG = _FIXTURES_DIR / "diag"


def _run(*args: str, cwd=None) -> subprocess.CompletedProcess:
    return subprocess.run(
        [str(_SERVER_BIN), *args], capture_output=True, text=True, cwd=cwd, timeout=60
    )


# ── REQ-CLI-01: bare binary aliases `lsp --stdio` ─────────────────────────────


def _frame(message: dict) -> bytes:
    body = json.dumps(message).encode()
    return b"Content-Length: %d\r\n\r\n" % len(body) + body


def _read_frame(stream) -> dict:
    header = b""
    while not header.endswith(b"\r\n\r\n"):
        chunk = stream.read(1)
        assert chunk, "server closed stdout before answering"
        header += chunk
    length = int(header.split(b":")[1].strip())
    return json.loads(stream.read(length))


def _handshake(argv: list[str]) -> dict:
    """initialize → wait for the response → shutdown → exit; return the response."""
    proc = subprocess.Popen(
        argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    )
    try:
        proc.stdin.write(
            _frame(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {"processId": None, "rootUri": None, "capabilities": {}},
                }
            )
        )
        proc.stdin.flush()
        response = _read_frame(proc.stdout)
        while response.get("id") != 1 or "method" in response:
            response = _read_frame(proc.stdout)
        proc.stdin.write(_frame({"jsonrpc": "2.0", "method": "initialized", "params": {}}))
        proc.stdin.write(_frame({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": None}))
        proc.stdin.write(_frame({"jsonrpc": "2.0", "method": "exit", "params": None}))
        proc.stdin.flush()
        return response
    finally:
        proc.kill()
        proc.wait(timeout=10)


@pytest.mark.parametrize("argv", [[], ["lsp"], ["lsp", "--stdio"]], ids=["bare", "lsp", "lsp-stdio"])
def test_req_cli_01_bare_binary_speaks_lsp_over_stdio(argv):
    response = _handshake([str(_SERVER_BIN), *argv])
    assert response["id"] == 1
    assert response["result"]["serverInfo"]["name"] == "sqlalchemy-lsp"
    assert "textDocumentSync" in response["result"]["capabilities"]


# ── REQ-CLI-11: stats ─────────────────────────────────────────────────────────


def test_req_cli_11_stats_json_counts_the_workspace():
    result = _run("stats", str(CLEAN_BLOG), "--output-format", "json")
    assert result.returncode == 0, result.stderr
    stats = json.loads(result.stdout)
    assert stats["models"] == 5
    assert stats["columns"] == 16
    assert stats["relationships"] == 10
    assert stats["foreign_keys"] == 4
    assert stats["migration_heads"] == 1
    assert stats["total_findings"] == 0
    assert stats["findings_by_code"] == {}


def test_req_cli_11_stats_text_lists_models_and_findings():
    result = _run("stats", str(DIAG / "w101"))
    assert result.returncode == 0, result.stderr
    assert "Models" in result.stdout and "Findings by code" in result.stdout
    assert "SQLA-W101" in result.stdout


@pytest.mark.parametrize("fixture", ["w101", "h206", "e301", "w701"])
def test_req_cli_11_stats_finding_counts_match_check(fixture: str):
    """`stats` and `check` count the same findings (same config, same engine)."""
    stats = json.loads(_run("stats", str(DIAG / fixture), "--output-format", "json").stdout)
    findings = json.loads(
        _run("check", str(DIAG / fixture), "--reporter", "json").stdout
    )
    by_code: dict[str, int] = {}
    for f in findings:
        by_code[f["code"]] = by_code.get(f["code"], 0) + 1
    assert stats["findings_by_code"] == by_code
    assert stats["total_findings"] == len(findings)


# ── REQ-CLI-12: schema ────────────────────────────────────────────────────────


@pytest.mark.parametrize(
    "fmt,marker",
    [("mermaid", "erDiagram"), ("graphviz", "digraph"), ("ascii", "┌")],
)
def test_req_cli_12_schema_formats(fmt: str, marker: str):
    result = _run("schema", str(CLEAN_BLOG), "--format", fmt)
    assert result.returncode == 0, result.stderr
    assert marker in result.stdout
    assert "Post" in result.stdout or "POST" in result.stdout


def test_req_cli_12_schema_output_writes_file_instead_of_stdout(tmp_path: pathlib.Path):
    target = tmp_path / "schema.md"
    printed = _run("schema", str(CLEAN_BLOG))
    result = _run("schema", str(CLEAN_BLOG), "--output", str(target))
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == ""
    assert target.read_text().strip() == printed.stdout.strip()


def test_req_schema_06_unwritable_output_path_fails_with_the_path(tmp_path: pathlib.Path):
    target = tmp_path / "missing-dir" / "schema.md"
    result = _run("schema", str(CLEAN_BLOG), "--output", str(target))
    assert result.returncode != 0
    assert str(target) in result.stderr
    assert not target.exists()


def test_req_cli_12_unknown_model_exits_non_zero_naming_the_model():
    result = _run("schema", str(CLEAN_BLOG), "--model", "Nope")
    assert result.returncode != 0
    assert "Nope" in result.stderr


def test_req_cli_12_scoped_schema_is_a_subset_of_the_full_schema():
    full = _run("schema", str(CLEAN_BLOG)).stdout
    scoped = _run("schema", str(CLEAN_BLOG), "--model", "Tag", "--hops", "1").stdout
    assert "TAG" in scoped
    assert len(scoped) < len(full)
    assert "PROFILE {" not in scoped  # two hops away from Tag


# ── F12 REQ-SCHEMA-03/06/11: workspace/executeCommand ────────────────────────


async def _full_schema(client: LanguageClient, *arguments):
    async def fetch():
        return await client.workspace_execute_command_async(
            types.ExecuteCommandParams(command="sqlalchemy.showSchema", arguments=list(arguments))
        )

    # The startup scan runs in the background. Take the schema only once every
    # clean_blog model is present and the output is unchanged across two
    # consecutive fetches, so the scan has stopped growing.
    models = ("user", "profile", "post", "comment", "tag")
    previous: str | None = None

    def scan_settled(schema: str | None) -> bool:
        nonlocal previous
        stable = bool(schema) and schema == previous
        previous = schema
        return stable and all(m in schema.lower() for m in models)

    return await wait_until_async(fetch, scan_settled, timeout=15.0)


async def test_execute_show_schema_matches_the_cli(client: LanguageClient):
    editor = await _full_schema(client)
    cli = _run("schema", str(CLEAN_BLOG)).stdout
    assert editor.strip() == cli.strip()


@pytest.mark.parametrize("fmt", ["mermaid", "graphviz", "ascii"])
async def test_execute_show_schema_formats_match_the_cli(client: LanguageClient, fmt: str):
    editor = await _full_schema(client, {"format": fmt})
    assert editor.strip() == _run("schema", str(CLEAN_BLOG), "--format", fmt).stdout.strip()


async def test_scoped_schema_matches_cli_model_and_hops(client: LanguageClient):
    """REQ-SCHEMA-06: `--model/--hops` and the editor command render the same neighbourhood."""
    await _full_schema(client)
    for hops in (0, 1, 2):
        editor = await client.workspace_execute_command_async(
            types.ExecuteCommandParams(
                command="sqlalchemy.showSchema",
                arguments=[{"model": "Post", "hops": hops}],
            )
        )
        cli = _run("schema", str(CLEAN_BLOG), "--model", "Post", "--hops", str(hops)).stdout
        assert editor.strip() == cli.strip(), f"hops={hops}"


async def test_scoped_schema_for_an_unknown_model_is_an_error(client: LanguageClient):
    await _full_schema(client)
    with pytest.raises(Exception) as err:
        await client.workspace_execute_command_async(
            types.ExecuteCommandParams(
                command="sqlalchemy.showSchema", arguments=[{"model": "Nope"}]
            )
        )
    assert "Nope" in str(err.value)


async def test_schema_command_rejects_malformed_arguments(client: LanguageClient):
    with pytest.raises(Exception):
        await client.workspace_execute_command_async(
            types.ExecuteCommandParams(
                command="sqlalchemy.showSchema", arguments=[{"format": "svg"}]
            )
        )


async def test_execute_show_migration_graph(client: LanguageClient):
    async def fetch():
        return await client.workspace_execute_command_async(
            types.ExecuteCommandParams(command="sqlalchemy.showMigrationGraph", arguments=[])
        )

    graph = await wait_until_async(fetch, lambda r: r and "b2c3d4e5" in r, timeout=15.0)
    assert "a1b2c3d4" in graph
