# F25 — Type Hierarchy

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** Opt-in `textDocument/prepareTypeHierarchy` with `typeHierarchy/supertypes` and `typeHierarchy/subtypes`. It walks the mapped-class hierarchy across the workspace: models, mixins, and declarative bases. It can start from a class name or from any string or identifier that names a model.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md), [E01-architecture](../foundations/E01-architecture.md)   ·   **Related:** [F04-hover](F04-hover.md), [F15-editor-integration](F15-editor-integration.md), [F22-semantic-tokens](F22-semantic-tokens.md)

> Requirement tag: **THI**   ·   Bead: `sqlalchemy-lsp-4mm`

---

## 1. Purpose & Scope

Questions like "which models use `TimestampMixin`?" and "where does `Post.id` come from?" are type-hierarchy questions. The server already resolves bases across files for inherited columns ([E30 §5.9](../foundations/E30-extraction-and-indexing.md#59-resolving-user-defined-base-classes)). This feature exposes that resolution as a hierarchy, and lets it start from strings such as `relationship("User")` that a Python LSP cannot follow.

Covered: the opt-in capability, prepare sites, item shape, supertypes, subtypes, item identity, and multi-server behavior.

## 2. Non-Goals / Out of Scope

- Hierarchies of plain Python classes and library classes (`DeclarativeBase`, `object`) — the Python LSP's (P5).
- Call hierarchy.
- Single-table vs joined-table inheritance semantics — the hierarchy is structural (`bases`), not a mapper configuration.

## 3. Background & Rationale

| Editor | Several servers on one buffer | Consequence for us |
|---|---|---|
| VS Code | Only the first provider (newest registration) is asked. If its prepare returns nothing, there is no fallback. | Ours would hide Pylance's/ty's hierarchy for every class. Hence opt-in (decision 1). |
| Neovim | `prepareTypeHierarchy` goes to all clients. Items are concatenated and the user picks; supertypes/subtypes go to the chosen item's client. | Safe; ours join the list. |
| Zed | Not supported (call hierarchy only). | Inert. |
| Helix | Not supported. | Inert. |

## 4. Concepts & Definitions

- **Hierarchy class** — an indexed model (`file_models`), a mixin (`file_mixins`: table-less inheritable classes, abstract bases included), or a declarative base (`FileFacts.declarative_bases`).
- **Base name** — an entry of `Model.bases` / `Mixin.bases` as written. Its last dotted segment is the name looked up (`mixins.TimestampMixin` → `TimestampMixin`).

## 5. Detailed Specification

### 5.1 Capability

**REQ-THI-01 — `typeHierarchyProvider` is advertised only when the client opts in.**

Only with `initializationOptions` `{"typeHierarchy": true}` does `initialize` advertise `typeHierarchyProvider: true`. Parsing rules are those of [REQ-SEM-01](F22-semantic-tokens.md#51-capability): unknown keys are ignored and malformed values mean `false`. Configuration is in [F15 §5.9](F15-editor-integration.md#59-opt-in-capabilities-initializationoptions).

### 5.2 Prepare

**REQ-THI-02 — Prepare answers on any site that resolves to a model or mixin, else `null`.**

`prepare(uri, pos, state)` answers in this order. (1) A hierarchy class whose name range contains `pos` (start ≤ pos ≤ end). (2) The site from `query::file_sites` whose `range` contains `pos` (earlier site on a tie), when its `target` is `SiteTarget::Model(name)`, whatever its kind or form: `relationship("User")`, `Mapped["User"]`, the table half of `ForeignKey("users.id")`, a `__tablename__` value, a `Model` mention in a string kwarg, the head of `ForeignKey(User.id)`, and an `op.*` table string. The name is resolved as a base name is (REQ-THI-03). (3) A base identifier in the header of a hierarchy class (`class Admin(Model)`, caret on `Model`; for `models.Model` only the last segment): the item of the class it resolves to. The result is one item. Any other position, or a name that resolves to no hierarchy class, returns `null`. Migration files are included: `op.add_column("posts", …)` prepares `Post`.

**REQ-THI-03 — An item names one class and identifies it by `data.name` and `data.uri`.**

| Field | Model | Mixin | Declarative base |
|---|---|---|---|
| `name` | class name | class name | class or variable name |
| `kind` | `Class` (5) | `Class` (5) | `Class` (5) |
| `detail` | `table users` (or `model` without `__tablename__`) | `mixin` (`abstract base` when abstract) | `declarative base` |
| `uri` | declaring file | declaring file | declaring file |
| `range` | `full_range` | `full_range` | the `class` / assignment statement |
| `selectionRange` | `name_range` | `name_range` | the name |
| `data` | `{"name": "<class>", "uri": "<file>"}` | same | same |

Ranges are byte ranges converted against `item.uri` ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)). Incoming `supertypes`/`subtypes` requests identify the class by `data.name` plus `data.uri` (falling back to `item.uri` when `data.uri` is missing or unparsable) and never by range, because ranges go stale after an edit. A missing or non-string `data.name`, or no hierarchy class of that name in that file, returns `null`. A model also indexed as a mixin, or a declarative base that declares attributes, is one class (model/mixin entry, `declarative base` detail for the base). Base names are resolved from the declaring file: the class of that name in the same file, else the class the file imports under that name (the import's module matched as a suffix of the candidate file's module path), else the only one in the workspace; an ambiguous name with no matching import resolves to nothing.

### 5.3 Supertypes and subtypes

**REQ-THI-04 — Supertypes are the class's resolvable bases, in written order.**

For a model or mixin, each base name is looked up as a hierarchy class (REQ-THI-03 resolution). Names that resolve to no hierarchy class are skipped: library classes, `object`, `Generic[...]`, keyword arguments. The order is the written order (`class N(ZMixin, Base, AMixin)` → `ZMixin`, `Base`, `AMixin`), not sorted. Duplicates are dropped, keeping the first. A declarative base has no recorded bases, so its supertypes are `null`. When nothing resolves, the result is `null`.

**REQ-THI-05 — Subtypes are every hierarchy class whose bases name the class.**

The server scans all models and mixins. Every one whose base names, by last segment, include the class is a subtype. The list is sorted by name, then URI. With none, the result is `null`. Each request resolves one level, so a base cycle (`A(B)`, `B(A)`) cannot loop.

**REQ-THI-06 — Answers come from the live index.**

Prepare, supertypes and subtypes read the current index on every request ([E07 REQ-DATA-13](../foundations/E07-data-model.md)). An item whose class was removed or renamed since prepare returns `null`.

## 6. UI Mockups

```
  Type Hierarchy: Post                              (editor's tree view)
  ▾ Post                        table `posts`   models/post.py
    ▾ Supertypes
        Base                    declarative base   models/base.py
        TimestampMixin          mixin              models/mixins.py
  ▾ TimestampMixin              mixin
    ▾ Subtypes
        Comment                 table `comments`
        Post                    table `posts`
        User                    table `users`
```

## 7. Visualizations

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart BT
    classDef base fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef mixin fill:#FFF3CD,stroke:#FFC107,color:#333
    classDef model fill:#D4EDDA,stroke:#28A745,color:#155724
    Base["Base (declarative base)"]:::base
    TS["TimestampMixin (mixin)"]:::mixin
    User["User"]:::model
    Post["Post"]:::model
    User -->|"supertype"| Base
    User -->|"supertype"| TS
    Post -->|"supertype"| Base
    Post -->|"supertype"| TS
```

## 8. Data Shapes

```json
{
  "name": "Post",
  "kind": 5,
  "detail": "table posts",
  "uri": "file:///clean-blog/models/post.py",
  "range": { "start": { "line": 8, "character": 0 }, "end": { "line": 20, "character": 0 } },
  "selectionRange": { "start": { "line": 8, "character": 6 }, "end": { "line": 8, "character": 10 } },
  "data": { "name": "Post", "uri": "file:///clean-blog/models/post.py" }
}
```

## 9. Examples & Use Cases

Ann uses Neovim with `init_options = { typeHierarchy = true }`. With the caret in `"Post"` of `relationship("Post")` in `user.py`, `vim.lsp.buf.typehierarchy("supertypes")` lists `Base` and `TimestampMixin`. On `TimestampMixin`, `subtypes` lists every model using it, across files.

## 10. Edge Cases & Failure Modes

- Client did not opt in → no provider.
- Caret on an unresolved `relationship("Ghost")` → `null`.
- Caret on an identifier other than a class declaration or attribute-form FK head → `null` (not a site).
- Base written as `mixins.TimestampMixin` → resolved by `TimestampMixin`.
- Base from a library (`DeclarativeBase`, `MappedAsDataclass`) → omitted.
- Legacy `Base = declarative_base()` → a declarative-base item whose range is the assignment.
- A class named in two files → REQ-THI-03 order; deterministic.
- Item with `data` missing or edited by the client → `null`.
- Class deleted between prepare and subtypes → `null`.
- Multi-byte class names → ranges correct under UTF-16.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** of `REQ-THI-NN` and §10 ([E17](../foundations/E17-testing.md#2-coverage-policy)). Unit tests are inline in `src/features/type_hierarchy.rs`; capability tests are in `src/server.rs`.

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| No option / malformed → no provider; `{"typeHierarchy": true}` → provider | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-THI-01 |
| Prepare from class name, relationship string, `Mapped["…"]`, FK table half, op table string; `null` elsewhere | unit | [mixin-hierarchy](#113-fixtures) | REQ-THI-02 |
| Item fields per kind; `data.name`; ranges against `item.uri`; collision order; bad `data` → `null` | unit | [mixin-hierarchy](#113-fixtures) | REQ-THI-03 |
| Supertypes in written order; dotted base; library bases skipped; declarative base → `null` | unit | [mixin-hierarchy](#113-fixtures) | REQ-THI-04 |
| Subtypes across files, sorted; cycle terminates | unit | [mixin-hierarchy](#113-fixtures) | REQ-THI-05 |
| Removed class after prepare → `null` | unit | [mixin-hierarchy](#113-fixtures) | REQ-THI-06 |

### 11.3 Fixtures

- **mixin-hierarchy** — inline sources: `base.py` (`class Base(DeclarativeBase)`), `mixins.py` (`TimestampMixin`, `SoftDeleteMixin(TimestampMixin)`), `models/user.py` and `models/post.py` using `Base` and the mixins (one via a dotted base `mixins.TimestampMixin`), a legacy `declarative_base()` file, a same-named class in two files, and an `A(B)`/`B(A)` cycle. Reused by the [F04](F04-hover.md) inherited-from and `used by N models` rows.

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-THI-01..06 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | `initialize` with `{"typeHierarchy": true}`; prepare on `class Post` | happy | One item, `data.name` = `Post` |
| E2E-02 | `typeHierarchy/supertypes` on that item | happy | `Base`, `TimestampMixin` |
| E2E-03 | `typeHierarchy/subtypes` on `TimestampMixin` | happy | Models using it, sorted |
| E2E-04 | `initialize` without options | error | No `typeHierarchyProvider` |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Read-only over the index; no network, no user code (P1). `data` round-trips through the client and is treated as untrusted: only a string `name` is read, and it is used only as a lookup key.
- Accessibility: the editor renders the tree; items carry text `detail`.

## 14. Open Questions & Decisions

- **Decision — opt-in only** (decision 1, 2026-12-03). VS Code asks one provider and has no fallback.
- **Decision — identity by `data.name` + `data.uri`.** Ranges go stale after edits; the class name within its declaring file is the key.
- **OQ-THI-1** — Whether to surface library bases (`DeclarativeBase`) as leaf items without a location.

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md) (`Model`, `Mixin`, `DeclarativeBaseFact`, REQ-DATA-16), [E30](../foundations/E30-extraction-and-indexing.md) (base resolution), [E01](../foundations/E01-architecture.md).
- **Related:** [F04](F04-hover.md) (inherited-from rows), [F15](F15-editor-integration.md) (opt-in config), [F22](F22-semantic-tokens.md) (shared options parsing).

## 16. Changelog

- **2026-12-03** — Test traceability re-checked against `src/features/type_hierarchy.rs` and `src/server.rs`; §11.4 cites no test names (rows map to §11.2), so no mapping change.
- **2026-12-03** — Initial draft (REQ-THI-01..06). Bead `sqlalchemy-lsp-4mm`.
- **2026-12-03** — Aligned with the implementation: prepare order incl. header base, item identity `{name, uri}`, base resolution (same file, then unique in workspace), actual `detail` strings, supertypes in written order, `null` when empty.
