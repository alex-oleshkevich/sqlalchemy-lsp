# F18 — Code Lens

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** Per-declaration summary lenses — `N FKs in · M relationships · K migrations` above a model class, and `head` / `N children` above a migration's `revision` line — resolved lazily and refreshed after each relink.
>
> **Depends on:** [constitution](../constitution.md), [E01-architecture](../foundations/E01-architecture.md), [E07-data-model](../foundations/E07-data-model.md), [F17-alembic-navigation](F17-alembic-navigation.md)   ·   **Related:** [F06-find-references](F06-find-references.md), [F13-alembic-support](F13-alembic-support.md), [F15-editor-integration](F15-editor-integration.md)

> Requirement tag: **LENS**   ·   Bead: `sqlalchemy-lsp-njq.6`

---

## 1. Purpose & Scope

A code lens is a line of muted text above a declaration that the editor can make clickable. This spec gives models and migrations a one-line summary of their place in the workspace — the numbers you would otherwise get by running find-references — and makes the line clickable where the client supports it.

This spec covers:

- The two lens kinds — model and migration ([§5.1](#51-which-lenses-exist)).
- Lazy resolution (`codeLens/resolve`) and the titles ([§5.2](#52-the-model-lens)–[§5.3](#53-the-migration-lens)).
- Refresh after a relink via `workspace/codeLens/refresh` ([§5.4](#54-resolve-and-refresh)).

## 2. Non-Goals / Out of Scope

- Lenses on columns, relationships, or `op.*` calls — v1 stops at class and `revision` lines.
- "Run migration" or any lens that executes something — the server never runs user code or touches a DB (P1, [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md)).
- A config toggle — editors let users hide lenses globally; a server-side `lens.enable` key is OQ-LENS-1.
- The numbers' own navigation — the click action shows [F06](F06-find-references.md) references; it adds no new search.

## 3. Background & Rationale

babel-lsp ships an analogous per-key usage lens; SQLAlchemy has the same need — "is anything still pointing at this model?" — answered today only by a find-references round-trip. Lenses are cheap here because every number is a lookup in an index already built for [F06](F06-find-references.md) and [F17](F17-alembic-navigation.md). The cost is *recomputation*: counts depend on other files, so the lens list is returned unresolved and each lens is resolved on demand (the same lazy pattern as [E01 REQ-ARCH-15](../foundations/E01-architecture.md)).

## 4. Concepts & Definitions

- **FKs in** — the number of foreign keys across the workspace that target this model's table, counted by the [REQ-REF-02](F06-find-references.md) rule. Not the FKs declared *on* the model.
- **Relationships** — the number of relationships declared on the model's class body (own, not inherited).
- **Migrations** — the number of *distinct migration files* with at least one `OpCall` whose `TableRef` equals the model's `table_name` ([REQ-ARN-07](F17-alembic-navigation.md)). `create_table` counts.
- **Children** — migrations naming this revision in `down_revision` ([REQ-ARN-04](F17-alembic-navigation.md)).

## 5. Detailed Specification

### 5.1 Which lenses exist

**REQ-LENS-01 — `textDocument/codeLens` returns one unresolved lens per model class and per migration revision line.**

The server advertises `codeLensProvider: { resolveProvider: true }`. For a file's request it returns: one lens per recognized model, ranged on the class-name line (`Model.name_range`); and, in an Alembic-candidate file, one lens ranged on the line of the `revision` literal (`revision_range`). Each lens carries `data` — `{ "kind": "model"|"revision", "uri": …, "name": "<Model>"|"<revision id>" }` — and **no** `command`. A file with neither returns `[]`. Mixins and abstract bases are not models and get no lens ([E30](../foundations/E30-extraction-and-indexing.md)). The request does no cross-file work.

### 5.2 The model lens

**REQ-LENS-02 — Resolving a model lens yields `N FKs in · M relationships · K migrations`.**

On `codeLens/resolve` with `kind: "model"`, the server counts N, M, K from the index ([§4](#4-concepts--definitions)) and sets `command.title` to ``{N} FK{s} in · {M} relationship{s} · {K} migration{s}`` — singular for exactly 1 (`1 FK in`, `1 relationship`, `1 migration`), plural otherwise (including 0). The `K` segment is **omitted** (`N FKs in · M relationships`) when the workspace holds no `migration_files`, so non-Alembic projects are not shown a meaningless `0 migrations`. A model with no `table_name` shows `0 FKs in` and `0 migrations`.

**REQ-LENS-03 — The model lens is clickable where the client can show references.**

`command.command` is `editor.action.showReferences` with arguments `[uri, position, locations]`, where `locations` is the [F06](F06-find-references.md) model-reference set (inbound FKs, relationship targets, subclasses) plus the [REQ-ARN-07](F17-alembic-navigation.md) `op.*` mentions. Clients that do not implement that command still display the title; clicking does nothing (documented in [F15](F15-editor-integration.md)). When all counts are zero, `locations` is empty and the command is still set so the title renders.

### 5.3 The migration lens

**REQ-LENS-04 — Resolving a revision lens yields `head` or `N children`.**

On `codeLens/resolve` with `kind: "revision"`, the title is `head` when no migration names the revision in `down_revision`, otherwise `1 child` / `N children`. `depends_on` links do not count ([REQ-ARN-04](F17-alembic-navigation.md)). The command is `editor.action.showReferences` over the [REQ-ARN-03](F17-alembic-navigation.md) child `down_revision` locations (empty for a head). A merge or branch point is not distinguished in the title — hover ([REQ-ARN-04](F17-alembic-navigation.md)) carries the role.

### 5.4 Resolve and refresh

**REQ-LENS-05 — Resolution is lazy and reads the live index; a vanished target yields an unchanged lens.**

`codeLens/resolve` computes from the index *at resolve time*, never from numbers cached in `data`. If the model or revision no longer exists (a relink between list and resolve), the lens is returned unchanged with no `command` — editors then show nothing (never a stale count, [REQ-ARCH-05](../foundations/E01-architecture.md)).

**REQ-LENS-06 — After a relink that changes the index, the server fires `workspace/codeLens/refresh` when supported.**

Counts depend on other files, so a Pass 2 relink can stale every visible lens. When the client advertised `workspace.codeLens.refreshSupport`, the server sends `workspace/codeLens/refresh` after each relink that changed the index ([E01 REQ-ARCH-13](../foundations/E01-architecture.md)); without support it skips the request and the client re-pulls on its own cadence. Refresh re-parses nothing.

## 6. UI Mockups

```
  1 FK in · 3 relationships · 4 migrations              <- click: show references
  class User(Base):
      __tablename__ = "users"

  head                                                 <- click: (none)
  revision = "0004_add_comments"
  down_revision = "0003_add_tags"
```

States: unresolved (no title) · resolved · target-vanished (nothing) · non-Alembic project (no `K`).

## 7. Visualizations

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
sequenceDiagram
    participant C as Client
    participant S as Server
    C->>S: textDocument/codeLens
    S-->>C: [lens{data}] (no command)
    C->>S: codeLens/resolve (visible lens)
    S-->>C: lens + command.title
    Note over S: Pass 2 relink changes index
    S->>C: workspace/codeLens/refresh
    C->>S: textDocument/codeLens (re-pull)
```

## 8. Data Shapes

```jsonc
// textDocument/codeLens — one entry (unresolved)
{ "range": { "start": { "line": 8, "character": 6 }, "end": { "line": 8, "character": 10 } },
  "data": { "kind": "model", "uri": "file:///clean-blog/models/user.py", "name": "User" } }

// codeLens/resolve — response
{ "range": { "...": "..." },
  "command": { "title": "1 FK in · 3 relationships · 4 migrations",
               "command": "editor.action.showReferences",
               "arguments": [ "file:///clean-blog/models/user.py", { "line": 8, "character": 6 }, [ { "uri": "…", "range": "…" } ] ] },
  "data": { "...": "..." } }
```

## 9. Examples & Use Cases

In `clean-blog`, `Post` is targeted by one FK (`Comment.post_id`), declares `author`, `comments`, `tags` (3 relationships), and table `posts` is named by `0002_add_posts` and `0005_…` → lens `1 FK in · 3 relationships · 2 migrations`. `0004_add_comments` is the head → lens `head`; `0002_add_posts` → `2 children` in [fork-history](F17-alembic-navigation.md#113-fixtures).

## 10. Edge Cases & Failure Modes

- Project with models but no migrations → `N FKs in · M relationships` (REQ-LENS-02).
- Model whose table is only touched by `create_table` → counts as 1 migration.
- Two `op.*` calls on one table in one migration → still 1 migration.
- Single-table-inheritance subclass → `table_name` shared with the base; K counts the shared table, N/M are per class.
- Client without `resolveProvider` support → the server still resolves on request; clients that ignore resolve show nothing (documented, not worked around).
- Half-typed file → lenses for what extracted; none for the broken class (P3).
- Duplicate revision ids → lens uses the indexed file; no crash.
- Multi-byte class names → lens range correct under both encodings.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** — every `REQ-LENS-NN` has a test; every §10 case has a test ([E17](../foundations/E17-testing.md#2-coverage-policy)).

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| List returns unresolved lenses with `data`, no `command`; none for mixins | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LENS-01 |
| Model title counts and pluralization (0, 1, N); `K` omitted without migrations | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LENS-02 |
| Model lens command carries FK + relationship + `op.*` locations | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LENS-03 |
| Revision lens `head` / `1 child` / `N children`; `depends_on` ignored | integration | [fork-history](F17-alembic-navigation.md#113-fixtures) | REQ-LENS-04 |
| Resolve reads live index; vanished target → unchanged | unit | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LENS-05 |
| `workspace/codeLens/refresh` sent after relink iff client supports it | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-LENS-06 |
| Ranges under UTF-8/UTF-16 | integration | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-LENS-01 |

### 11.3 Fixtures

Shared: [clean-blog](../foundations/E17-testing.md#clean-blog), [non-ascii](../foundations/E17-testing.md#non-ascii), [fork-history](F17-alembic-navigation.md#113-fixtures).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-LENS-01..06 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Open `user.py`, request lens, resolve each | happy | Title `…FKs in · … relationships · … migrations` |
| E2E-02 | Add an FK to `User` in `post.py` | happy | `workspace/codeLens/refresh` arrives; re-resolved N increments |
| E2E-03 | Delete the only migration touching `users` | happy | `K` drops after refresh |
| E2E-04 | Resolve a lens after its model was renamed | error | Lens returned without `command` |
| E2E-05 | Client without refresh support | error | No refresh request is sent |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Local files only; titles contain counts and no file contents.
- Baseline: resolve is O(files) over cached facts; budget per [E01 §8](../foundations/E01-architecture.md#8-performance-budgets).

## 14. Open Questions & Decisions

- **Decision — counts are inbound (`FKs in`).** Matches "who depends on me", the reason to look at a lens.
- **Decision — `editor.action.showReferences`.** De-facto standard client command; no server-defined command to maintain.
- **OQ-LENS-1** — `lens.enable` config key for clients that cannot hide lenses.

## 15. Cross-References

- **Depends on:** [E01 REQ-ARCH-13/15](../foundations/E01-architecture.md), [E07](../foundations/E07-data-model.md), [F17](F17-alembic-navigation.md), [F06](F06-find-references.md).
- **Related:** [F13](F13-alembic-support.md), [F15](F15-editor-integration.md).

## 16. Changelog

- **2026-12-01** — Initial draft (REQ-LENS-01..06): model and migration lenses, lazy resolve, `workspace/codeLens/refresh`. Moves "Code Lens" out of the roadmap's parked list. Bead `njq.6`.
- **2026-12-01** — Implementation status: `features/code_lens.rs`. Command arguments are built with byte-column positions; the server converts them via `convert_command_positions`. The revision lens is ranged on the `revision` literal (`revision_range`, quotes included). Resolve never touches `lens.range`. `FKs in` counts distinct FK literal locations; `migrations` counts files, with every `op.*` table-string a reference location.
- **2026-12-03** — The `FKs in` locations point at the FK literal's table half (`users` of `"users.id"`), matching [REQ-REF-02](F06-find-references.md).
