# F24 — Selection Range

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** `textDocument/selectionRange` ("expand selection") that steps through the structure inside SQLAlchemy/Alembic strings. In `"users.id"` it selects `id`, then `users.id`, then the quoted literal, then the call, then outward. Every other position gets the plain tree-sitter ancestor chain.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E01-architecture](../foundations/E01-architecture.md)   ·   **Related:** [F22-semantic-tokens](F22-semantic-tokens.md), [F23-document-highlight](F23-document-highlight.md), [F15-editor-integration](F15-editor-integration.md)

> Requirement tag: **SEL**   ·   Bead: `sqlalchemy-lsp-4mm`

---

## 1. Purpose & Scope

A string is one syntax node, so a syntax-based "expand selection" jumps from the caret straight to the whole literal. The server knows the names inside the string: `users` and `id` in `"users.id"`, `Post` and `author_id` in `"[Post.author_id]"`, each token of `"all, delete-orphan"`. It inserts those levels before the literal.

Covered: the capability, the chain for string sites, the plain chain everywhere else, and the response contract.

## 2. Non-Goals / Out of Scope

- Structure for strings that hold no reference site (plain text, SQL in `text()`). They get the plain chain.
- Identifier-aware steps (`User` → `User.id`) beyond what tree-sitter nodes give. The plain chain already covers attribute nodes.

## 3. Background & Rationale

Decision 3 keeps selection range always on, because no first-class editor lets our answer displace a better one:

| Editor | Several servers on one buffer | Consequence for us |
|---|---|---|
| VS Code | Merged across all providers; a failing provider is ignored. | Our string levels join Pylance's ranges. |
| Neovim | `vim.lsp.buf.selection_range` (0.12+) asks the first client only. The default `an`/`in` maps use tree-sitter for Python and do not reach the LSP. | Only reached by explicit mapping; harmless. |
| Zed | Not supported (tree-sitter "select larger syntax node"). | Inert. |
| Helix | Not supported (tree-sitter only). | Inert. |

Off string sites the plain ancestor chain answers, so a client that asks only us still gets a full expand-selection.

## 4. Concepts & Definitions

- **String site**, `chain`, `literal` — the `RefSite` fields ([E07 REQ-DATA-16](../foundations/E07-data-model.md#59-the-reference-site-read-model)). `range` is the name, `chain` the dotted reference holding it when larger (`users.id`, `Post.created_at`), and `literal` the string's content without quotes.
- **Plain chain** — the smallest tree-sitter node containing the position, then each ancestor up to `module`.

## 5. Detailed Specification

**REQ-SEL-01 — `selectionRangeProvider` is always advertised.**

`initialize` advertises `selectionRangeProvider: true` with no opt-in.

**REQ-SEL-02 — One `SelectionRange` per requested position, in request order.**

`selection_ranges(uri, positions, state)` returns a list of the same length and order as `positions`. Each entry is the innermost range, and its `parent` links run outward to the `module` range. It returns `null` only when the file has no parse tree (`WorkspaceState::tree_for` yields none).

**REQ-SEL-03 — On a string site the chain is: name → dotted reference → string content → string node → plain chain of the string node's parent.**

When the position lies on a site from `query::file_sites` (start ≤ pos ≤ end, earlier site on a tie) whose `literal` is `Some`, the levels are, innermost first:

1. the site's `range` (`id`);
2. the site's `chain`, when present (`users.id`, `Post.author_id`);
3. the site's `literal`, the content without quotes;
4. the tree-sitter `string` node, with prefix and quotes;
5. the plain chain of that node's parent: `argument_list`, `call`, `keyword_argument`, … up to `module`.

A level whose range equals the level inside it is dropped, so every parent strictly contains its child. Example: in `"users.id"` the chain equals the literal and appears once. Sites cover every string row of [F22 §5.3](F22-semantic-tokens.md#53-sites-that-produce-tokens), and also unresolved and keyword sites: structure does not depend on resolution.

**REQ-SEL-04 — Every other position gets the plain chain.**

On an identifier site, on a string with no site at the position, or anywhere else, the entry is the plain chain. It starts from the smallest node, named or anonymous, whose range contains the position. Ancestors whose range equals their child's are dropped. A position past the end of the file gets the `module` range alone.

**REQ-SEL-05 — Ranges honour the negotiated encoding at every level.**

The server converts each level's range recursively through the `parent` links ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)). Sites come from the live index; the tree from `tree_for`.

## 6. UI Mockups

```
  relationship(foreign_keys="[Post.author_id]")      caret in author_id
                                   ▔▔▔▔▔▔▔▔▔           1  author_id
                              ▔▔▔▔▔▔▔▔▔▔▔▔▔▔           2  Post.author_id
                             ▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔          3  [Post.author_id]
                            ▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔         4  "[Post.author_id]"
               ▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔         5  foreign_keys=…  (then argument_list, call, …)
```

## 7. Visualizations

| Position | Innermost levels |
|---|---|
| `id` in `ForeignKey("users.id")` | `id` → `users.id` (= content, once) → `"users.id"` → `argument_list` → … |
| `delete-orphan` in `cascade="all, delete-orphan"` | `delete-orphan` → `all, delete-orphan` → `"all, delete-orphan"` → `keyword_argument` → … |
| `User` in `Mapped["User"]` | `User` → `"User"` → the enclosing annotation nodes → … |
| `User` in `relationship(User)` (identifier) | plain: `identifier` → `argument_list` → `call` → … |

## 8. Data Shapes

```json
[
  {
    "range": { "start": { "line": 11, "character": 61 }, "end": { "line": 11, "character": 63 } },
    "parent": {
      "range": { "start": { "line": 11, "character": 55 }, "end": { "line": 11, "character": 63 } },
      "parent": { "range": { "...": "..." }, "parent": { "...": "..." } }
    }
  }
]
```

## 9. Examples & Use Cases

In VS Code, Ann expands the selection from inside `author_id` in `foreign_keys="[Post.author_id]"`. Each step widens one level as in §6. To rename the column in the string she stops at step 1; to replace the whole reference, at step 2.

## 10. Edge Cases & Failure Modes

- Several positions in one request (multi-cursor) → one entry each, same order.
- Position on an unresolved site (`"Ghost"`) → string levels still apply (REQ-SEL-03).
- Position on the quotes or on `.` between FK halves → the adjacent half when it touches, else the plain chain from the `string` node's children.
- A site without `chain` (`"User"`) → name, then content when larger, then the string node.
- f-string or escaped literal → no site → plain chain.
- File with parse errors → chain through `ERROR` nodes as tree-sitter built them.
- No tree → `null`.
- Multi-byte names → every level converted under UTF-16.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** of `REQ-SEL-NN` and §10 ([E17](../foundations/E17-testing.md#2-coverage-policy)). Unit tests are inline in `src/features/selection_range.rs`.

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| `selectionRangeProvider` advertised with no options | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-SEL-01 |
| Result length and order equal the positions; no tree → `null` | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-SEL-02 |
| FK half, string-kwarg mention, cascade token, annotation string: levels in order, equal levels collapsed, parents strictly contain children | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-SEL-03 |
| Identifier, non-site string, past-EOF → plain chain | unit | [string-sites](F22-semantic-tokens.md#113-fixtures) | REQ-SEL-04 |
| Nested ranges converted under UTF-16 | unit | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-SEL-05 |

### 11.3 Fixtures

Reuses [string-sites](F22-semantic-tokens.md#113-fixtures).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-SEL-01..05 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Selection range at `id` in `"users.id"` | happy | `id` → `users.id` → `"users.id"` → … → module |
| E2E-02 | Selection range at a plain identifier | happy | Plain tree-sitter chain |
| E2E-03 | Two positions in one request | happy | Two entries, request order |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Read-only over the index and the cached tree; no network, no user code (P1).
- Accessibility: ranges only; the editor renders the selection.

## 14. Open Questions & Decisions

- **Decision — always on** (decision 3). VS Code merges providers and the other editors either ask one server or never ask, so no default answer is displaced.
- **Decision — structure does not need resolution.** Unresolved and keyword sites still get string levels, because selection is about shape, not meaning.

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md) (REQ-DATA-16), [E01](../foundations/E01-architecture.md).
- **Related:** [F22](F22-semantic-tokens.md), [F23](F23-document-highlight.md), [F15](F15-editor-integration.md).

## 16. Changelog

- **2026-12-03** — Test traceability re-checked against `src/features/selection_range.rs`; §11.4 cites no test names (rows map to §11.2), so no mapping change.
- **2026-12-03** — Initial draft (REQ-SEL-01..05). Bead `sqlalchemy-lsp-4mm`.
