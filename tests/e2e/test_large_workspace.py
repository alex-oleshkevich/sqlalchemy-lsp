"""E01 §8 performance budgets against the generated `large-workspace` (E17 §5).

Run with ``pytest tests/e2e -m slow``.  Budgets scale with
``SQLA_LSP_PERF_FACTOR`` (default 1 for a release binary given via
``SQLA_LSP_BIN``, 5 for the default debug build, which is several times
slower than the release build the budgets describe).
"""

import os
import statistics
import time

import pytest
from lsprotocol import types
from pytest_lsp import LanguageClient

from conftest import wait_until, wait_until_async, workspace_uri

FILES = 600
REVISIONS = 200
GENERATE = {"files": FILES, "columns": 8, "revisions": REVISIONS}
FACTOR = float(os.environ.get("SQLA_LSP_PERF_FACTOR", "1" if os.environ.get("SQLA_LSP_BIN") else "5"))
DEBOUNCE = 0.3  # E01 REQ-ARCH-04 relink debounce

pytestmark = [
    pytest.mark.slow,
    pytest.mark.parametrize("client", [{"generate": GENERATE}], indirect=True),
]


def _p95(samples: list[float]) -> float:
    ordered = sorted(samples)
    return ordered[min(len(ordered) - 1, int(len(ordered) * 0.95))]


async def test_initial_scan_and_relink_stay_within_budget(client: LanguageClient, tmp_path):
    # Initial scan + index build + pass 2: ≤ 2 s per 1,000 indicator-matched files.
    broken = workspace_uri(tmp_path, "models", "m_broken.py")
    await wait_until(
        lambda: any(d.code == "SQLA-E301" for d in client.diagnostics.get(broken, [])),
        timeout=120.0,
    )
    scan = time.monotonic() - client.initialized_at
    matched = FILES + REVISIONS + 2
    assert scan <= 2.0 * matched / 1000 * FACTOR, f"scan took {scan:.2f}s for {matched} files"

    # Relink latency after a single-file edit: debounce + ≤ 100 ms.
    uri = workspace_uri(tmp_path, "models", "m00010.py")
    text = (tmp_path / "workspace" / "models" / "m00010.py").read_text()
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(uri=uri, language_id="python", version=1, text=text)
        )
    )
    await wait_until(lambda: uri in client.diagnostics, timeout=30.0)
    line = next(i for i, l in enumerate(text.split("\n")) if l.startswith("    c0:"))
    started = time.monotonic()
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=2),
            content_changes=[
                types.TextDocumentContentChangePartial(
                    range=types.Range(
                        start=types.Position(line=line, character=0),
                        end=types.Position(line=line, character=0),
                    ),
                    text="    c0: Mapped[str] = mapped_column(String(50))\n",
                )
            ],
        )
    )
    await wait_until(
        lambda: any(d.code == "SQLA-E103" for d in client.diagnostics.get(uri, [])),
        timeout=30.0,
        interval=0.01,
    )
    relink = time.monotonic() - started
    assert relink <= DEBOUNCE + 0.1 * FACTOR + 0.1, f"relink took {relink:.3f}s"

    # Hover p95 ≤ 50 ms.
    hover_line = next(i for i, l in enumerate(text.split("\n")) if l.startswith("    c1:"))
    samples = []
    for _ in range(40):
        t0 = time.monotonic()
        hover = await client.text_document_hover_async(
            types.HoverParams(
                text_document=types.TextDocumentIdentifier(uri=uri),
                position=types.Position(line=hover_line, character=5),
            )
        )
        samples.append(time.monotonic() - t0)
        assert hover is not None
    assert _p95(samples) <= 0.05 * FACTOR + 0.02, f"hover p95 {_p95(samples):.3f}s"

    # workspace/diagnostic with every id unchanged: p95 ≤ 100 ms.
    async def pull(previous):
        return await client.workspace_diagnostic_async(
            types.WorkspaceDiagnosticParams(
                previous_result_ids=[
                    types.PreviousResultId(uri=u, value=v) for u, v in previous.items()
                ]
            )
        )

    first = await wait_until_async(
        lambda: pull({}), lambda r: len(r.items) >= matched - 1, timeout=60.0
    )
    ids = {i.uri: i.result_id for i in first.items}
    samples = []
    for _ in range(10):
        t0 = time.monotonic()
        report = await pull(ids)
        samples.append(time.monotonic() - t0)
    assert all(
        isinstance(i, types.WorkspaceUnchangedDocumentDiagnosticReport) for i in report.items
    )
    assert _p95(samples) <= 0.1 * FACTOR + 0.05, f"workspace/diagnostic p95 {_p95(samples):.3f}s"
