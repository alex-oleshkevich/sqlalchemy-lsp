# F22 — Semantic Tokens

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-03
>
> **Purpose:** Opt-in `textDocument/semanticTokens/full` that colors the names inside SQLAlchemy and Alembic string literals — `"users.id"`, `relationship("User")`, `cascade="all, delete-orphan"`, `op.add_column("posts", …)` — by what they resolve to, and leaves every identifier to the Python LSP.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E01-architecture](../foundations/E01-architecture.md)   ·   **Related:** [F23-document-highlight](F23-document-highlight.md), [F24-selection-range](F24-selection-range.md), [F15-editor-integration](F15-editor-integration.md), [F21-relationship-string-expressions](F21-relationship-string-expressions.md)

> Requirement tag: **SEM**   ·   Bead: `sqlalchemy-lsp-4mm`

---

## 1. Purpose & Scope

A Python highlighter paints `"users.id"` as one opaque string. The server knows `users` is the `User` table and `id` its column, and that `"delete-orphan"` is a cascade keyword. Semantic tokens carry that knowledge as color — only inside string literals, only when the name resolves.

Covered: the opt-in capability, the legend and kind→type mapping, the string sites that produce tokens, the unresolved and keyword rules, and the per-editor layering that motivates the opt-in.

## 2. Non-Goals / Out of Scope

- Tokens for identifiers (`class User`, `User.id`, `relationship(User)`) — the Python LSP owns code coloring (P5, [ADR-007](../decisions/ADR-007-companion-to-python-lsp.md)).
- `semanticTokens/range` and `semanticTokens/full/delta` — not advertised (`range: false`, `delta: false`).
- Raw SQL inside `text()` / `execute()` — [ADR-004](../decisions/ADR-004-exclude-rawsql-and-drift.md).

## 3. Background & Rationale

Editors combine semantic tokens from several servers differently, and one of them makes a companion's tokens destructive. Per-editor behavior (upstream sources read 2026-12-03):

| Editor | Several servers on one buffer | Consequence for us |
|---|---|---|
| VS Code | One provider wins: the newest registration in the top selector group, first non-null result. Any non-null result replaces the primary's tokens for the file. | Our tokens would replace Pylance's/basedpyright's coloring in every file where we answer. Hence opt-in, and `null` for files with no token. |
| Neovim | Layered: one extmark namespace per client. | Safe; ours paint string interiors on top. |
| Zed | Layered, but semantic tokens are off by default (language setting `semantic_tokens`: `off` / `combined` / `full`); a later `language_servers` entry wins on overlap. | Safe once the user sets `combined`. |
| Helix | Not supported; never requested. | Nothing to do. |

Restricting tokens to string interiors (decision 4) means that where layering exists, our tokens never fight the Python server's identifier tokens.

## 4. Concepts & Definitions

- **Reference site** — a `query::RefSite` from `query::file_sites`: a name range, a `SiteKind`, an optional resolved `SiteTarget`, and the enclosing string literal's content range when the site is inside a string ([E07 REQ-DATA-16](../foundations/E07-data-model.md#59-the-reference-site-read-model)).
- **String site** — a reference site whose `literal` is set.
- **Keyword site** — a `SiteKind::Keyword` site: a cascade token in `CASCADE_TOKENS` or a `lazy=` value in `LAZY_VALUES`. Its `target` is always `None`.

## 5. Detailed Specification

### 5.1 Capability

**REQ-SEM-01 — `semanticTokensProvider` is advertised only when the client opts in.**

The server reads `InitializeParams.initializationOptions` as `{"semanticTokens"?: bool, "typeHierarchy"?: bool}`. Unknown keys are ignored; a missing, non-object or malformed value means defaults (all `false`). Only with `"semanticTokens": true` does `initialize` advertise `semanticTokensProvider: { legend, full: true, range: false }`; otherwise the capability is absent and no token request is answered. Per-editor configuration is in [F15 §5.9](F15-editor-integration.md#59-opt-in-capabilities-initializationoptions).

### 5.2 Legend and mapping

**REQ-SEM-02 — The legend is fixed; each site kind maps to one token type.**

`semantic_tokens::legend()` returns token types `[class, type, property, variable, enumMember]` (indices 0–4) and modifiers `[declaration, readonly]` (bits `1`, `2`).

| `SiteKind` | Token type | Modifiers |
|---|---|---|
| `Model` | `class` | — |
| `Table` | `type` | — |
| `Column`, `Relationship` | `property` | — |
| `Revision` | `variable` | `readonly` |
| `Keyword` | `enumMember` | — |

A site with `declaration: true` adds `declaration`. The own `revision` literal of a migration is therefore `variable` + `readonly` + `declaration`.

### 5.3 Sites that produce tokens

**REQ-SEM-03 — Tokens come only from string sites that resolve, plus valid keyword sites.**

`semantic_tokens(uri, state)` walks `query::file_sites(uri, state)` and emits one token per site whose `literal` is `Some` and whose `target` is `Some`, plus one per keyword site. Identifier sites (`literal: None`) never produce a token, resolved or not. The string sites, from the E07 coverage:

| Site | Kind → type |
|---|---|
| `__tablename__ = "users"` value | `Table` → `type` + `declaration` |
| `mapped_column("db")` / `Column("db")` first positional, `name="db"` | `Column` → `property` + `declaration` |
| FK strings — model and mixin `ForeignKey("t.c")`, `ForeignKeyConstraint` refcolumns, Core `Table` column FKs, migration `OpCall.foreign_keys` | table half `Table` → `type`; column half `Column` → `property` |
| `__table_args__` column strings (`Index`, `UniqueConstraint`, `PrimaryKeyConstraint`, `ForeignKeyConstraint` local columns) | `Column` → `property` |
| `relationship("User")` / `"pkg.mod.User"` target (class segment only) | `Model` → `class` |
| `back_populates="posts"` | `Relationship` → `property` |
| `secondary="post_tags"` | `Table` → `type` |
| `Model.attr` mentions in `order_by` / `foreign_keys` / `remote_side` / `primaryjoin` / `secondaryjoin` strings, and `string_fk_refs` | model half `class`; attribute half `property` |
| `cascade="…"` tokens in `CASCADE_TOKENS` | `Keyword` → `enumMember` |
| `lazy="…"` value in `LAZY_VALUES` | `Keyword` → `enumMember` |
| `Mapped["User"]`, `Mapped[list["User"]]`, `Optional["User"]` annotation strings | `Model` → `class` |
| `association_proxy("rel", "attr")` | `property`, `property` |
| `@validates("a", "b")` arguments | `property` |
| Core `Table("t", …)` name; its `Column("c")` names | `type` + `declaration`; `property` + `declaration` |
| Migration `op.*` table strings (`table_name`, `referent_table`) | `Table` → `type` |
| Migration column strings (`column_name`, `new_column_name`, `create_table` columns, `column_refs`, `remote_columns`) | `Column` → `property` |
| Migration `revision` literal; `down_revision` / `depends_on` members | `Revision` → `variable` + `readonly` (+ `declaration` on the own revision) |

**REQ-SEM-04 — Unresolved names stay string-colored; keywords are emitted only when valid.**

A string site with `target: None` — an FK to an unindexed table, `relationship("Missing")`, a dangling `down_revision`, a column the op table's model lacks — produces no token, so the editor keeps its string color (P4: no color over a guess). Keyword sites exist only for tokens in the closed vocabularies (`CASCADE_TOKENS`, `LAZY_VALUES`); a misspelled `"delet"` gets no token, which leaves the typo visibly plain beside the `SQLA-W408` squiggle.

### 5.4 Response

**REQ-SEM-05 — The response is a sorted, non-overlapping, single-line token list in the client's encoding, or `null`.**

Each `AbsToken` carries a single-line byte range (a site never spans lines; a site that does is skipped). The server converts each range to the negotiated position encoding ([E01 REQ-ARCH-10](../foundations/E01-architecture.md#56-protocol-conduct)), then `encode` delta-encodes the sorted list into `SemanticToken`s (`deltaLine`, `deltaStart`, `length`, `tokenType`, `tokenModifiersBitset`). When the file yields no token — not indexed, not a SQLAlchemy/Alembic file, or no resolving string — the handler returns `null`, never `{ "data": [] }`, so in VS Code the primary server's tokens stand for that file.

**REQ-SEM-06 — Tokens are computed from the live index on each request.**

Every request recomputes from `query::file_sites` over the current index ([E07 REQ-DATA-13](../foundations/E07-data-model.md)); nothing is cached between requests. A target that resolves after a relink is colored on the next request.

**REQ-SEM-07 — The server asks the client to re-request tokens when the index changes.**

When `"semanticTokens": true` is set and the client advertises `workspace.semanticTokens.refreshSupport`, the server sends `workspace/semanticTokens/refresh` after pass 1 and after each relink. A cross-file change then recolors open files without an edit in them. Without the client capability, or with the option off, no refresh is sent, and the change shows on the next token request, as REQ-SEM-06 describes.

## 6. UI Mockups

```
  author_id: Mapped[int] = mapped_column(ForeignKey("users.id"))
                                                     ▔▔▔▔▔ ▔▔
                                                     type  property
  author: Mapped["User"] = relationship(back_populates="posts", cascade="all, delete-orphan")
                  ▔▔▔▔                                  ▔▔▔▔▔            ▔▔▔  ▔▔▔▔▔▔▔▔▔▔▔▔▔
                  class                                 property         enumMember ×2
  editor: Mapped["Ghost"] = relationship()      <- "Ghost" unresolved: stays string-colored
```

## 7. Visualizations

```mermaid
%%{init: {'theme': 'base', 'themeVariables': {'fontSize': '14px'}}}%%
flowchart LR
    classDef src fill:#CCE5FF,stroke:#4A90D9,color:#004085
    classDef dec fill:#FFF3CD,stroke:#FFC107,color:#333
    classDef out fill:#D4EDDA,stroke:#28A745,color:#155724
    classDef none fill:#F8D7DA,stroke:#DC3545,color:#721C24
    site["RefSite"]:::src
    kw{"Keyword?"}:::dec
    lit{"inside a string?"}:::dec
    res{"target resolved?"}:::dec
    tok["token (kind → type, + modifiers)"]:::out
    skip["no token"]:::none
    site --> kw
    kw -->|"yes"| tok
    kw -->|"no"| lit
    lit -->|"no (identifier)"| skip
    lit -->|"yes"| res
    res -->|"no"| skip
    res -->|"yes"| tok
```

## 8. Data Shapes

```json
{
  "semanticTokensProvider": {
    "legend": {
      "tokenTypes": ["class", "type", "property", "variable", "enumMember"],
      "tokenModifiers": ["declaration", "readonly"]
    },
    "full": true,
    "range": false
  }
}
```

`ForeignKey("users.id")` at line 11, columns 55–60 and 61–63 (UTF-8), as the first two tokens of a file:

```json
{ "data": [11, 55, 5, 1, 0,   0, 6, 2, 2, 0] }
```

## 9. Examples & Use Cases

Ann uses Neovim with basedpyright and sets `init_options = { semanticTokens = true }`. In `models/post.py`, `users` in `ForeignKey("users.id")` takes her theme's type color and `id` its property color; `"posts"` in `back_populates` is a property; `"delete-orphan"` an enum member. In `0002_add_posts.py`, `"posts"` in `op.add_column` is a type and the `revision` string a read-only variable. Identifier coloring is unchanged: it still comes from basedpyright.

## 10. Edge Cases & Failure Modes

- Client did not opt in → no `semanticTokensProvider`; no tokens.
- `initializationOptions` is `null`, a string, or `{"semanticTokens": "yes"}` → defaults, capability absent.
- File with no SQLAlchemy/Alembic strings, or not indexed → `null`.
- Dotted target `"models.user.User"` → one `class` token on `User` only.
- FK whose table resolves but column does not → `type` token on the table half only.
- FK to a Core-only table → `type` (target `Table`), column half `property` (`CoreColumn`).
- `cascade="all, bogus"` → one `enumMember` (`all`); `bogus` plain.
- f-string, byte string, implicit concatenation, or a literal with escapes → no sites, no tokens.
- Dangling `down_revision` → no token.
- Multi-byte names (`non-ascii`) → `deltaStart` and `length` in UTF-16 code units when UTF-16 was negotiated.
- Mid-scan or parse errors → tokens for recovered sites only, never wrong ones.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%**. Every `REQ-SEM-NN` and every §10 case is covered ([E17](../foundations/E17-testing.md#2-coverage-policy)). Unit tests are inline in `src/features/semantic_tokens.rs`; capability tests are in `src/server.rs`.

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| No option / `false` / malformed → no provider; `true` → provider with legend, `full: true`, `range: false` | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-SEM-01 |
| Legend order; kind→type table; `declaration` on declaration sites; `readonly` on revisions | unit | [string-sites](#113-fixtures) | REQ-SEM-02 |
| One token per resolving string site, for every row of §5.3; identifier sites never | unit | [string-sites](#113-fixtures) | REQ-SEM-03 |
| Unresolved FK/target/revision → no token; valid cascade/lazy → `enumMember`; invalid → none | unit | [string-sites](#113-fixtures), [bad-fk](../foundations/E17-testing.md#bad-fk) | REQ-SEM-04 |
| Delta encoding of a sorted list; UTF-16 lengths; empty file → `null` | unit | [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-SEM-05 |
| Token appears after the target model is added and relinked | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-SEM-06 |
| Refresh sent after pass 1 and relink only when the client advertises `workspace.semanticTokens.refreshSupport` and the option is on; none otherwise | integration | [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-SEM-07 |

### 11.3 Fixtures

- **string-sites** — inline sources: a model file with every §5.3 model-side site (incl. a mixin, `ForeignKeyConstraint`, a Core `Table`, `association_proxy`, `@validates`, `Mapped["…"]`, all six string kwargs), and a migration with every op-side site (incl. `create_foreign_key` and `create_index`). Each has one resolving and one unresolved variant per site. Reused by [F23](F23-document-highlight.md) and [F24](F24-selection-range.md).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-SEM-01..07 | rows of §11.2, in order |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | `initialize` with `{"semanticTokens": true}`; request tokens for `post.py` | happy | FK halves, relationship target, `back_populates`, cascade tokens |
| E2E-02 | `initialize` without options | happy | No `semanticTokensProvider` in the result |
| E2E-03 | Request tokens for a migration | happy | Table, column, and revision tokens |
| E2E-04 | Request tokens for a plain Python file | error | `null` |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- Read-only over the in-memory index; no network, no user code (P1). Inputs are a URI and the init options, which are validated by shape. Malformed values fall back to the defaults.
- Accessibility: tokens add color on top of the editor's own; no meaning is carried by color alone, because the same facts are available as text through hover ([F04](F04-hover.md)).

## 14. Open Questions & Decisions

- **Decision — opt-in only** (decision 1, 2026-12-03). VS Code queries a single provider, so tokens on by default would replace Pylance's coloring.
- **Decision — strings only, resolved only** (decision 4). Identifiers are the Python LSP's. An unresolved name stays plain instead of being colored by a guess.
- **Decision — refresh after index changes** (2026-12-03). The server sends `workspace/semanticTokens/refresh` after pass 1 and relink when the client supports it (REQ-SEM-07). This resolves the former OQ-SEM-1.

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md) (`RefSite`, REQ-DATA-16), [E01](../foundations/E01-architecture.md) (encoding, dispatch).
- **Related:** [F15](F15-editor-integration.md) (opt-in config), [F23](F23-document-highlight.md), [F24](F24-selection-range.md) (the same sites), [F21](F21-relationship-string-expressions.md) (string-kwarg mentions).

## 16. Changelog

- **2026-12-03** — Test traceability re-checked against `src/features/semantic_tokens.rs` and `src/server.rs`; §11.4 cites no test names (rows map to §11.2), so no mapping change.
- **2026-12-03** — REQ-SEM-07 added: `workspace/semanticTokens/refresh` after pass 1 and relink when the client advertises `workspace.semanticTokens.refreshSupport` and `semanticTokens` is on. The refresh non-goal is removed and OQ-SEM-1 resolved.
- **2026-12-03** — Initial draft (REQ-SEM-01..06). Bead `sqlalchemy-lsp-4mm`.
