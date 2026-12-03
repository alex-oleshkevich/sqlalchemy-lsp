# F23 — Document Highlight

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** `textDocument/documentHighlight` on a SQLAlchemy/Alembic string. With the caret in `"users"` of `ForeignKey("users.id")`, every reference to the same model in the file is highlighted: other FK table halves, `relationship("User")`, `Mapped["User"]`, `__tablename__`, and `class User`. Off strings the server returns `null`, so the Python LSP answers.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E01-architecture](../foundations/E01-architecture.md)   ·   **Related:** [F22-semantic-tokens](F22-semantic-tokens.md), [F24-selection-range](F24-selection-range.md), [F06-find-references](F06-find-references.md), [F15-editor-integration](F15-editor-integration.md)

> Requirement tag: **HLT**   ·   Bead: `sqlalchemy-lsp-4mm`

---

## 1. Purpose & Scope

Editors highlight the other occurrences of the symbol under the caret. Inside a string they have no symbol, so nothing is highlighted. The server resolves the string and highlights the other sites in the file that resolve to the same target, which are often spelled differently: `"users"`, `"User"`, and `User` all name one model.

Covered: the capability, the caret rule (strings only, `null` elsewhere), what counts as the same target, highlight kinds, and multi-server behavior.

## 2. Non-Goals / Out of Scope

- Highlights when the caret is on an identifier. The Python LSP answers those (P5); we return `null`.
- Cross-file occurrences — owned by [F06](F06-find-references.md).
- Highlights for keyword sites (cascade tokens, `lazy` values). They have no target ([REQ-HLT-02](#51-when-the-server-answers)).

## 3. Background & Rationale

Editors pick between servers for this request in different ways. Answering `null` off our sites is what keeps the primary server working:

| Editor | Several servers on one buffer | Consequence for us |
|---|---|---|
| VS Code | First good result wins, newest registration first. `null` falls through to the next provider; `[]` is a valid answer and stops the chain. `editor.occurrencesHighlightFromAllProviders` (default `false`) merges all providers. | We must return `null`, never `[]`, off our sites, or the Python server's identifier highlights go blank. |
| Neovim | Union of all clients, on `vim.lsp.buf.document_highlight()`. | Safe. |
| Zed | Only the first capable server in `language_servers` order is asked. The Python default puts basedpyright first. | Ours is asked only if listed first. Then the Python server's highlights are lost wherever we return `null`. |
| Helix | The first server in `language-servers` order with the `document-highlight` feature is asked. The feature can be routed with `only-features` / `except-features`. | Routing it to us loses the Python server's identifier highlights. The default order leaves it with the Python server. |

The capability is always advertised (decision 2) because it is harmless where the client merges or falls through, and inert where it asks the first server only.

## 4. Concepts & Definitions

- **String site**, **reference site** — see [F22 §4](F22-semantic-tokens.md#4-concepts--definitions) and [E07 REQ-DATA-16](../foundations/E07-data-model.md#59-the-reference-site-read-model).
- **Same target** — two sites whose `SiteTarget` values are equal (`Model("User")`, `Column{model: "User", attr: "id"}`, …), regardless of `SiteKind` or spelling.

## 5. Detailed Specification

### 5.1 When the server answers

**REQ-HLT-01 — `documentHighlightProvider` is always advertised.**

`initialize` advertises `documentHighlightProvider: true` with no opt-in.

**REQ-HLT-02 — The server answers only on a resolving string site; elsewhere it returns `null`.**

`document_highlights(uri, pos, state)` takes the site from `query::file_sites(uri, state)` whose `range` contains `pos` (start ≤ pos ≤ end; on a tie between adjacent sites the earlier one wins). It answers only when that site has `literal: Some` and `target: Some`. In every other case it returns `null`, never `[]`: no site, an identifier site, an unresolved string site, a keyword site, a file that is not indexed, a position past the end.

### 5.2 What is highlighted

**REQ-HLT-03 — Every site in the file with the same target is highlighted: string and identifier sites, declarations as `Write`.**

The result holds one `DocumentHighlight` for each site in the same file whose `target` equals the caret site's target, the caret site included. Identifier sites count, so the caret in `"User"` also highlights `class User` and `ForeignKey(User.id)`'s `User`. Each range is the site's `range` (the name only, not its `chain` or literal). Kind is `Write` (3) for `declaration: true` sites and `Read` (2) otherwise. Highlights are sorted by position and never repeat a range.

Matching is by target, so these match:

| Caret on | Also highlighted (same file) |
|---|---|
| `users` in `ForeignKey("users.id")` (`Model("User")`) | `relationship("User")`, `Mapped["User"]`, `class User` / its `__tablename__` value, other `users` halves |
| `id` in `"users.id"` (`Column{User, id}`) | `User.id` mentions in string kwargs, `ForeignKey(User.id)`'s `id`, the `id` attribute declaration |
| `"posts"` in `op.add_column("posts", …)` (`Model("Post")`) | every other op table string naming `posts` |
| `"ae1027a6"` in `down_revision` (`Revision`) | the same id elsewhere in the file |

**REQ-HLT-04 — Ranges honour the negotiated encoding; answers come from the live index.**

Ranges are converted per [E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct). Each request recomputes from the current index ([E07 REQ-DATA-13](../foundations/E07-data-model.md)).

## 6. UI Mockups

```
  author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))   <- caret in "users"
                                                     ░░░░░          Read
  author: Mapped["User"] = relationship(back_populates="posts")
                  ░░░░                                             Read
  def x(self): return "users"                                      (plain string: not a site, no highlight)
```

## 7. Visualizations

| Caret position | Response |
|---|---|
| Resolving string site | highlights of every same-target site in the file |
| Unresolved string site | `null` |
| Keyword site (`"delete-orphan"`) | `null` |
| Identifier (`User`, `User.id`) | `null` (Python LSP answers) |
| Anything else | `null` |

## 8. Data Shapes

```json
[
  { "range": { "start": { "line": 3, "character": 6 }, "end": { "line": 3, "character": 10 } }, "kind": 3 },
  { "range": { "start": { "line": 11, "character": 53 }, "end": { "line": 11, "character": 58 } }, "kind": 2 }
]
```

## 9. Examples & Use Cases

In `models/post.py`, Ann places the caret in `"users"` of `ForeignKey("users.id")`. `User` is declared in `models/user.py`, so the result holds this site and the `Mapped["User"]` on `author`. The `class User` declaration is in another file and is not included. In `models/user.py`, the caret in `__tablename__ = "users"` highlights the value (`Write`) and `class User` (`Write`).

## 10. Edge Cases & Failure Modes

- Caret on `relationship(User)` (identifier) → `null`.
- Caret on the quote characters or on `.` between FK halves → the adjacent half when the position touches its range, else `null`.
- Caret on `"Ghost"` (unresolved) → `null`.
- Caret on `"delete-orphan"` → `null`.
- The only same-target site is the caret site → a one-element list.
- f-string / escaped literal → no sites → `null`.
- Not indexed, or mid-scan → `null`, or highlights for the sites that are indexed. Never wrong ones.
- Multi-byte names → ranges correct under UTF-8 and UTF-16.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** of `REQ-HLT-NN` and §10 ([E17](../foundations/E17-testing.md#2-coverage-policy)). Unit tests are inline in `src/features/document_highlight.rs`.

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| `documentHighlightProvider` advertised with no options | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-HLT-01 |
| Identifier, unresolved, keyword, off-site, unindexed → `null` (not `[]`) | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-HLT-02 |
| FK table half ↔ relationship target ↔ `Mapped["…"]` ↔ class name; column half ↔ attribute; op table strings; revision ids; `Write` on declarations | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-HLT-03 |
| Ranges under UTF-16; fresh after relink | unit | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-HLT-04 |

### 11.3 Fixtures

Reuses [string-sites](F22-semantic-tokens.md#113-fixtures).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-HLT-01..04 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Highlight at `"users"` in `post.py` | happy | FK half and `Mapped["User"]` highlighted |
| E2E-02 | Highlight at a plain identifier | error | `null` |
| E2E-03 | Highlight at an unresolved FK string | error | `null` |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Read-only over the in-memory index; no network, no user code (P1).
- Accessibility: the editor renders highlights. We only supply ranges and Read/Write kinds.

## 14. Open Questions & Decisions

- **Decision — `null`, not `[]`** (decision 2). VS Code stops at the first non-null result, so `[]` would blank the Python server's highlights.
- **Decision — strings only.** Identifier highlights duplicate the Python LSP's, so we leave them to it.

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md) (REQ-DATA-16), [E01](../foundations/E01-architecture.md).
- **Related:** [F22](F22-semantic-tokens.md), [F24](F24-selection-range.md), [F06](F06-find-references.md), [F15](F15-editor-integration.md).

## 16. Changelog

- **2026-12-03** — Test traceability re-checked against `src/features/document_highlight.rs`; §11.4 cites no test names (rows map to §11.2), so no mapping change.
- **2026-12-03** — Initial draft (REQ-HLT-01..04). Bead `sqlalchemy-lsp-4mm`.
