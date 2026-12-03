# F19 — Document Links

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** `textDocument/documentLink` on foreign-key strings, relationship target strings, and `op.*` table strings — each a clickable link to the target model's file and line.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E01-architecture](../foundations/E01-architecture.md)   ·   **Related:** [F05-go-to-definition](F05-go-to-definition.md), [F13-alembic-support](F13-alembic-support.md), [F17-alembic-navigation](F17-alembic-navigation.md)

> Requirement tag: **LNK**   ·   Bead: `sqlalchemy-lsp-njq.8`

---

## 1. Purpose & Scope

Editors render a document link as an underlined, ctrl/cmd-clickable range — no cursor positioning, no keybinding. SQLAlchemy strings that name another model are natural links: `ForeignKey("users.id")`, `relationship("Post")`, `op.add_column("posts", …)`. This is the same resolution as [F05](F05-go-to-definition.md) delivered as a link list, which works in clients and surfaces (Markdown previews, review tools, plain-text modes) where go-to-definition is not bound or not available.

Covered: the three link sites, the URI fragment contract, and the unresolved-target rule.

## 2. Non-Goals / Out of Scope

- Links for URLs in comments or docstrings — the Python LSP owns those (P5).
- Links on column strings in `op.*`, `back_populates`, and the own-column strings of `__table_args__` — navigation there stays go-to-definition ([F05](F05-go-to-definition.md)). OQ-LNK-1.
- `documentLink/resolve` — targets are computed eagerly (cheap index lookups), so `resolveProvider` is `false`.

## 3. Background & Rationale

Each site already resolves to a `Location` in F05. A link needs a *URI* only, so the line travels in a `#L<n>` fragment — the convention understood by VS Code, Zed, and GitHub-style tooling. Eager targets keep the contract simple and avoid a resolve round-trip per visible link.

## 4. Concepts & Definitions

- **Link site** — one of: the string of a `ForeignKey(...)`; the string target of `relationship(...)`; the table-name string of an `op.*` call.
- **Target line** — the 1-based line of the resolved definition's range start.

## 5. Detailed Specification

### 5.1 Link sites

**REQ-LNK-01 — The server advertises `documentLinkProvider` and returns links for the three sites.**

`documentLinkProvider: { resolveProvider: false }`. For a file the handler returns a `DocumentLink` for each site that resolves:

1. **FK string** — two links on each `"table.column"` literal, split at the last dot: the **table half** (`users`; `schema.users` stays one half) targets the model's class line, the **column half** (`id`) targets the column's definition ([REQ-DEF-01](F05-go-to-definition.md)). When the table resolves but the column does not, only the table half is a link. A literal whose text cannot be split (escapes) links whole: to the column, else the model's class line. The literal is the argument of a mapped column's `ForeignKey(...)`, a referred column of a `ForeignKeyConstraint` in `__table_args__`, or the `ForeignKey(...)` of a Core `Table(...)` column. A table half naming no model (a Core-only table) is not a link.
2. **Relationship target string** — the string content of `relationship("Post")` (positional or `argument=`); for a dotted target (`"models.user.User"`) only the class segment (`User`). Target: the target model's class line.
3. **`op.*` table string** — the `TableRef.range` of an `OpCall` in an Alembic-candidate file: the operation's table and, for `op.create_foreign_key`, its referent table. Target: the owning model's class line via `table_index` ([REQ-DEF-06](F05-go-to-definition.md)).

Attribute-form FKs (`ForeignKey(User.id)`) and class-symbol relationship targets are not strings and are not links (go-to-definition covers them).

### 5.2 Target URI and tooltip

**REQ-LNK-02 — `target` is the target file's `file://` URI with a `#L<n>` line fragment; `tooltip` names the symbol.**

`target` = the file URI as stored in the index (percent-encoded exactly once) + `#L` + the 1-based target line. Example: `file:///clean-blog/models/user.py#L9`. `tooltip` is ``Open `User.id` `` (FK column half), ``Open `User` `` (FK table half and relationship), or ``Open model `Post` for table `posts` `` (`op.*`). No column fragment is added — line only.

### 5.3 Unresolved and degenerate targets

**REQ-LNK-03 — Unresolved targets produce no link; ranges never overlap; ranges honour the negotiated encoding.**

A string whose target does not resolve in the index (unindexed table, unknown model, mid-scan) yields **no link** — never a link to a guessed or empty file (P4). Links in one response never overlap. All ranges are content ranges (without quotes) converted per [E01 REQ-ARCH-10](../foundations/E01-architecture.md). A link whose target is in the same file is still returned (a self-referential FK links to its own line).

**REQ-LNK-04 — Links gate on SQLAlchemy/Alembic context (P5) and recompute from the live index.**

Only constructs resolved as SQLAlchemy (`ForeignKey`, `relationship` via the symbol table, [REQ-EXTRACT-07](../foundations/E30-extraction-and-indexing.md)) or Alembic (`op.*` in a migration candidate) produce links; an unrelated `foreign_key("a.b")` call or `op.x` outside a migration does not. After a relink the links reflect the new index on the next request (no stale data, [REQ-ARCH-05](../foundations/E01-architecture.md)); no refresh request exists for document links in LSP 3.17.

## 6. UI Mockups

```
  author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
                                                     ‾‾‾‾‾ ‾‾   <- two underlined links
                                   tooltip: Open `User`   Open `User.id`
```

## 7. Visualizations

| Site | Resolver | Target line |
|---|---|---|
| `ForeignKey("users.id")` | F05 REQ-DEF-01/02 | `users` → class; `id` → column def |
| `relationship("Post")` | F05 REQ-DEF-03 | class |
| `op.add_column("posts", …)` | F05 REQ-DEF-06 | class |

## 8. Data Shapes

```json
{
  "range": { "start": { "line": 11, "character": 67 }, "end": { "line": 11, "character": 69 } },
  "target": "file:///clean-blog/models/user.py#L9",
  "tooltip": "Open `User.id`"
}
```

## 9. Examples & Use Cases

Open `post.py` in a Markdown-capable diff viewer: in `ForeignKey("users.id")`, `users` underlines and opens `class User`; `id` underlines and opens `models/user.py` at the `id` line. In `0002_add_posts.py`, `"posts"` in `op.add_column("posts", …)` links to `class Post`.

## 10. Edge Cases & Failure Modes

- FK to an unindexed table → no link.
- FK where table resolves but column missing → table half links to the class line; column half has no link.
- `relationship("Missing")` → no link (the `SQLA-W3xx` diagnostic reports it).
- Forward reference with module path (`"models.user.User"`) → resolved by trailing class name when unique, else no link; only the class segment `User` is linked.
- Two sites on one line → two non-overlapping links.
- Same-file target → link to own file.
- Non-ASCII path → URI percent-encoded; fragment unaffected.
- Mid-scan → fewer links, never wrong ones.
- `op.create_table("new", …)` with no model → no link.
- File with parse errors → links for sites that extracted.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** — every `REQ-LNK-NN` and every §10 case ([E17](../foundations/E17-testing.md#2-coverage-policy)).

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| FK string → column line link; capability advertised without resolve | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LNK-01 |
| FK column missing → class-line fallback | integration | [fk-column-not-found](../foundations/E17-testing.md#fk-column-not-found) | REQ-LNK-01 |
| `relationship("Post")` link; attribute-form FK has none | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LNK-01 |
| `op.*` table string → model line | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LNK-01 |
| URI form `…#L<n>`, 1-based; tooltip text per site | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LNK-02 |
| Unresolved → no link; no overlap; same-file target | integration | [bad-fk](../foundations/E17-testing.md#bad-fk), [rel-target-not-found](../foundations/E17-testing.md#rel-target-not-found) | REQ-LNK-03 |
| Ranges under UTF-8/UTF-16 | integration | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-LNK-03 |
| Non-SQLAlchemy lookalike / non-migration `op.` → none; fresh after edit | integration | [alias-fake-symbol](../foundations/E17-testing.md#alias-fake-symbol) | REQ-LNK-04 |

### 11.3 Fixtures

Shared only (linked above).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-LNK-01..04 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Request links for `post.py` | happy | FK + relationship links with `#L` targets |
| E2E-02 | Request links for a migration | happy | `op.*` table links |
| E2E-03 | Rename a model's file target line by editing; re-request | happy | `#L` updated |
| E2E-04 | FK to table not indexed | error | No link for it |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Targets are workspace file URIs only; no external URLs are ever produced. No network (P1).
- Accessibility: tooltips carry text names; links add no color-only signal ([constitution §4.6](../constitution.md)).

## 14. Open Questions & Decisions

- **Decision — line-only fragments.** Column offsets are not portable across clients.
- **OQ-LNK-1** — Links on `op.*` column strings and `back_populates` values.

## 15. Cross-References

- **Depends on:** [F05](F05-go-to-definition.md), [E07](../foundations/E07-data-model.md), [E01](../foundations/E01-architecture.md).
- **Related:** [F13](F13-alembic-support.md), [F17](F17-alembic-navigation.md).

## 16. Changelog

- **2026-12-01** — Initial draft (REQ-LNK-01..04). Moves "Document Links" out of the roadmap's parked list. Bead `njq.8`.
- **2026-12-01** — Implementation status: `features/document_link.rs`. Link ranges are normalised from the extractor's string range to the literal's content range (quotes stripped; attribute, f-string and multi-line sites are skipped); links also cover mixin-declared FK/relationship strings; requires the file's source in `file_sources`.
- **2026-12-03** — REQ-LNK-01/02: the FK string is two links — table half → model class line, column half → column line — instead of one link over the whole literal.
- **2026-12-03** — REQ-LNK-01: FK-string links also cover `ForeignKeyConstraint` referred columns and Core `Table` column FKs; a dotted relationship target links its class segment only; `op.create_foreign_key`'s referent table string links to its model.
