# F21 — Relationship String Expressions

> **Status:** Draft
>
> **Version:** 0.1   ·   **Last updated:** 2026-12-01
>
> **Purpose:** Completion, go-to-definition, and hover inside the *string-evaluated* kwargs of `relationship(...)` — `secondary="…"`, `foreign_keys="[…]"`, `order_by="…"`, `remote_side="…"`, `primaryjoin="…"`, `secondaryjoin="…"` — where `Model.attr` names are written as text.
>
> **Depends on:** [constitution](../constitution.md), [E07-data-model](../foundations/E07-data-model.md), [E30-extraction-and-indexing](../foundations/E30-extraction-and-indexing.md)   ·   **Related:** [F03-completions](F03-completions.md), [F04-hover](F04-hover.md), [F05-go-to-definition](F05-go-to-definition.md), [F06-find-references](F06-find-references.md), [F07-rename](F07-rename.md)

> Requirement tag: **SEK**   ·   Bead: `sqlalchemy-lsp-njq.3`

---

## 1. Purpose & Scope

SQLAlchemy lets a relationship's configuration refer to classes declared *later* by passing a string that it `eval`s at mapper-configuration time: `relationship("Post", foreign_keys="[Post.author_id]", order_by="Post.created_at.desc()")`. Python LSPs see an opaque string; the server knows every model and column. This spec makes those strings navigable and completable.

This spec covers:

- **Extraction** of the six kwargs' string values and the `Model.attr` mentions inside them ([§5.1](#51-extraction)).
- **`secondary="…"` completion** — table names, Core tables included ([§5.2](#52-secondary-completion)).
- **`Model.attr` completion** inside the expression kwargs ([§5.3](#53-expression-completion)).
- **Definition and hover** on a `Model.col` mention ([§5.4](#54-definition-and-hover-on-a-mention)–[§5.5](#55-hover)).

## 2. Non-Goals / Out of Scope

- **Evaluating** the expression — never; the server tokenizes only (P1). `and_(Post.a == User.b)` is scanned for dotted names, not interpreted.
- **Diagnostics** for unresolvable mentions — not added in v1 (the existing relationship rules in [F01](F01-orm-correctness-diagnostics.md) are unchanged); OQ-SEK-1.
- **Rename** of mentions — [F07](F07-rename.md) rewrites only positively-resolved references; string-expression mentions are out of its set in v1 (OQ-SEK-2).
- **Non-string forms** — `foreign_keys=[Post.author_id]` and `order_by=Post.created_at` are Python expressions; go-to-definition/hover/completion there belong to the Python LSP (P5).
- **Callable (`lambda`) forms** — `lambda: Post.author_id` — likewise the Python LSP's.

## 3. Background & Rationale

These kwargs are where relationship typos hide, because nothing parses them until the first query. They have a tiny grammar in practice — dotted `Model.attr` names plus punctuation and SQL helper calls — which a tokenizer can read without evaluating. Completion offers models, then columns after the `.`; the same tokenizer gives definition and hover for free. `secondary=` is different: the whole string is a table *name* (or a Core `Table` variable name for the non-string form), so it completes against table names.

## 4. Concepts & Definitions

- **Expression kwarg** — one of `foreign_keys`, `order_by`, `remote_side`, `primaryjoin`, `secondaryjoin` whose value is a single string literal.
- **Mention** — within an expression kwarg's string, a dotted chain `Name.attr` whose head `Name` is an indexed model name (resolved by [E30](../foundations/E30-extraction-and-indexing.md) rules). Carries the model, the attribute, and a range for each half.
- **Core table** — a module-level `Table("name", metadata, …)` recorded in `FileFacts.core_tables` ([E07 REQ-DATA-14](../foundations/E07-data-model.md)).

## 5. Detailed Specification

### 5.1 Extraction

**REQ-SEK-01 — String values of the six kwargs are extracted with content ranges, and tokenized into mentions.**

For each `relationship(...)` call, [E30 REQ-EXTRACT-12](../foundations/E30-extraction-and-indexing.md) records `Relationship.string_kwargs: Vec<StringKwarg { kwarg, text, content_range, mentions }>` for `secondary`, `foreign_keys`, `order_by`, `remote_side`, `primaryjoin`, `secondaryjoin`. Only a single plain string literal is recorded: f-strings, implicit/explicit concatenation, and non-string values are skipped. `mentions` come from a small tokenizer over `text`: identifiers and dots; quoted substrings, numbers, operators, brackets, and commas are separators. A dotted chain is a **mention** when its head is an indexed model name; the rest of the chain's first segment is the attribute (`Post.created_at.desc()` → mention `Post.created_at`; `.desc()` is ignored). Heads that are not models (`and_`, `func`, `desc`, `foreign`, `remote`, builtins) are ignored. The tokenizer never evaluates and never fails — an unterminated string or stray punctuation yields the mentions found so far (P3).

### 5.2 `secondary` completion

**REQ-SEK-02 — `secondary="…"` completes table names from models and Core tables.**

Inside the string of `secondary=`, the server offers every known table name — `table_index` keys (model tables) plus the names of Core `Table(...)` declarations across `file_facts` — filtered by the prefix typed in the quotes. Each item's detail names its source: `Model User` or `Core table post_tags (models/post.py)`. The inserted text is the table name only. Offered at the bare `=` position as a quoted snippet `secondary="$1"`. Silent outside a `relationship(...)` call (P5) and for a non-string `secondary=post_tags` (the Python LSP completes the variable).

### 5.3 Expression completion

**REQ-SEK-03 — Expression kwargs complete model names, then columns after `.`.**

Inside the string of `foreign_keys=`, `order_by=`, `remote_side=`, `primaryjoin=`, or `secondaryjoin=`, the position is classified by the token under the cursor:

- **Head position** (start of the string, or after `[`, `(`, `,`, an operator, or whitespace; the typed prefix is a bare identifier fragment): offer indexed model names, filtered by prefix. The relationship's own model and its target are sorted first.
- **After `Name.`** where `Name` is an indexed model: offer that model's **columns** (attribute names), with detail `{type} · {Model}.{col}`; each inserts the bare attribute name. Relationship attributes are not offered in v1 (they are rarely valid in these kwargs).
- **After `Name.attr.`** (a second dot): no completions; the member is a SQLAlchemy `ColumnElement` method (`desc`, `asc`, `in_`), owned by the Python LSP.
- **`Name` not an indexed model**: nothing (P4).

The triggers are the advertised `.` and `"`/`'` ([REQ-CMP-16](F03-completions.md)); the string-kwarg context is recognised by [REQ-CMP-02](F03-completions.md)'s enclosing-call resolution. For `foreign_keys="[`, the opening `[` is part of the expression, not a separator for trigger purposes: completion still fires after it.

### 5.4 Definition and hover on a mention

**REQ-SEK-04 — Go-to-definition on a mention resolves to the model or the column.**

With the cursor on the model half (`Post` of `Post.author_id`) the server returns the model's class-name range; on the attribute half, the column's `name_range` (relationship attribute if the name is a relationship). When the model resolves but the attribute does not, definition falls back to the model's class (consistent with [REQ-DEF-02](F05-go-to-definition.md)); when the model does not resolve, `null` (P4). A table name inside `secondary="post_tags"` resolves through `table_index` to its model, else to the Core `Table(...)` declaration's name range; unresolved → `null`.

### 5.5 Hover

**REQ-SEK-05 — Hover on a mention renders the model or column card.**

The model half renders the [F04 model card](F04-hover.md#59-the-model-card); the attribute half renders the [F04 column card](F04-hover.md#52-the-column-card--the-headline-cross-referenced-hover). An unresolved attribute on a resolved model renders `` No column `x` on model `Post`. ``; an unresolved head renders nothing (`null`). Hover on `secondary="post_tags"` renders the owning model card, or a Core-table card (`Core table post_tags — columns: post_id, tag_id (models/post.py)`) when no model owns it. The returned `range` is the half under the cursor.

### 5.6 Gating

**REQ-SEK-06 — Everything here fires only in a `relationship(...)` string kwarg of a recognized SQLAlchemy model file, from live facts.**

The `relationship` callee is resolved via the symbol table ([REQ-EXTRACT-07](../foundations/E30-extraction-and-indexing.md)), so aliased forms (`sa_orm.relationship`) work and a lookalike function does not. Results come from the live index each request ([REQ-ARCH-05](../foundations/E01-architecture.md)). Ranges follow the negotiated position encoding ([REQ-ARCH-10](../foundations/E01-architecture.md)); string content ranges account for the quote prefix and escapes of the literal.

## 6. UI Mockups

```
  posts: Mapped[list["Post"]] = relationship(
      "Post",
      foreign_keys="[Post.█]"
                         ┌──────────────────────────────┐
                         │ author_id   int · Post.author_id │
                         │ id          int · Post.id        │
                         │ title       str · Post.title     │
                         └──────────────────────────────┘
      secondary="█"            ← post_tags (Core table, models/post.py) · users (User) · …
```

## 7. Visualizations

| Cursor context | Candidates | REQ |
|---|---|---|
| `secondary="…"` | tables + Core tables | REQ-SEK-02 |
| `foreign_keys="[…` head | model names | REQ-SEK-03 |
| `foreign_keys="[Post.…` | `Post` columns | REQ-SEK-03 |
| `order_by="Post.created_at.…` | none | REQ-SEK-03 |

## 8. Data Shapes

```rust
// src/model/types.rs — owned by E07; see REQ-DATA-05
pub struct StringKwarg {
    pub kwarg: String,                 // "foreign_keys" | "order_by" | "remote_side" | "primaryjoin" | "secondaryjoin" | "secondary"
    pub text: String,                  // the literal's decoded content
    pub content_range: Range,          // content only, no quotes
    pub mentions: Vec<Mention>,        // empty for `secondary`
}
pub struct Mention { pub model: String, pub model_range: Range, pub attr: Option<String>, pub attr_range: Option<Range> }
```

Completion/definition/hover payloads are the standard shapes of [F03 §8](F03-completions.md#8-data-shapes), [F05](F05-go-to-definition.md), [F04 §8](F04-hover.md#8-data-shapes).

## 9. Examples & Use Cases

In `clean-blog`'s `Post`, `tags` is `relationship("Tag", secondary="post_tags")`. Typing `secondary="po` offers `post_tags` (Core table) and `posts` (Model Post) (REQ-SEK-02). In `Comment`, `replies = relationship("Comment", foreign_keys="[Comment.parent_id]", remote_side="Comment.id")`: typing `foreign_keys="[Comment.` offers `Comment`'s columns (REQ-SEK-03); ctrl-click on `parent_id` lands on `Comment.parent_id` (REQ-SEK-04); hovering `Comment.id` shows the column card (REQ-SEK-05).

## 10. Edge Cases & Failure Modes

- f-string or concatenated value → not recorded; no features (REQ-SEK-01).
- `order_by="desc(Post.created_at)"` → mention `Post.created_at` found through the call syntax; `desc` ignored.
- `Post.created_at.desc()` → only `Post.created_at` is the mention; second dot yields no completion (REQ-SEK-03).
- Unterminated string while typing → completion still works on the typed prefix; no crash (P3).
- `secondary="nope"` → no definition, hover `null`; [F01](F01-orm-correctness-diagnostics.md) rules unchanged.
- `secondary=` bound to a Core table whose variable differs from the table name → `post_tags` the *name* string completes, the variable form is the Python LSP's.
- Lookalike `relationship` from another library → nothing (REQ-SEK-06).
- Model name shadowed by a Python builtin or helper → resolved only if it is an indexed model.
- String with escapes (`"Post.\x61uthor"`) → the tokenizer reads decoded text; ranges map back to source; if the mapping is ambiguous the mention is skipped.
- Multi-byte attribute names → ranges correct under both encodings.
- Mid-scan → models not indexed yet complete as nothing, never as guesses.

## 11. Testing

### 11.1 Scope & coverage

Target: **100%** — every `REQ-SEK-NN` and every §10 case ([E17](../foundations/E17-testing.md#2-coverage-policy)).

### 11.2 Test plan

| Behavior / scenario | Type | Fixtures | Verifies |
|---|---|---|---|
| Extraction of the six kwargs; f-string/concatenation skipped; mention tokenization incl. `desc(…)`, `.desc()` tail, unterminated string | unit | [string-kwargs](#113-fixtures) | REQ-SEK-01 |
| `secondary="` completes model tables and Core tables with source detail; non-string skipped | integration | [string-kwargs](#113-fixtures), [clean-blog](../foundations/E17-testing.md#clean-blog) | REQ-SEK-02 |
| `foreign_keys="[` / `order_by="` head completion = model names, own/target first | integration | [string-kwargs](#113-fixtures) | REQ-SEK-03 |
| After `Post.` → `Post` columns; second dot → none; unknown head → none | integration | [string-kwargs](#113-fixtures) | REQ-SEK-03 |
| Definition on model half, column half, missing attr fallback, `secondary` table / Core table | integration | [string-kwargs](#113-fixtures) | REQ-SEK-04 |
| Hover on model half, column half, missing attr text, `secondary` Core card | integration | [string-kwargs](#113-fixtures) | REQ-SEK-05 |
| Aliased `relationship`; lookalike gets nothing; fresh after edit; ranges UTF-8/UTF-16 | integration | [alias-construct](../foundations/E17-testing.md#alias-construct), [non-ascii](../foundations/E17-testing.md#non-ascii) | REQ-SEK-06 |

### 11.3 Fixtures

- **string-kwargs** — `clean-blog` with `Post.tags` (`secondary="post_tags"`), `Comment.replies` (`foreign_keys="[Comment.parent_id]"`, `remote_side="Comment.id"`), and `User.posts` (`order_by="Post.created_at.desc()"`, `primaryjoin="User.id == Post.author_id"`). Reused by [F03](F03-completions.md), [F04](F04-hover.md), [F05](F05-go-to-definition.md).

### 11.4 Requirement coverage

| Requirement | Covered by |
|---|---|
| REQ-SEK-01 | extraction/tokenizer unit tests |
| REQ-SEK-02 | `secondary` completion tests |
| REQ-SEK-03 | head / after-dot / second-dot completion tests |
| REQ-SEK-04 | definition tests |
| REQ-SEK-05 | hover tests |
| REQ-SEK-06 | gating, alias, freshness, encoding tests |

## 12. End-to-End Test Plan

| # | Journey | Path | Expected outcome |
|---|---|---|---|
| E2E-01 | Type `secondary="po` | happy | `post_tags`, `posts` offered |
| E2E-02 | Type `foreign_keys="[Comment.` | happy | `Comment` columns offered |
| E2E-03 | Ctrl-click `parent_id` in the string | happy | Lands on `Comment.parent_id` |
| E2E-04 | Hover `Comment.id` | happy | Column card |
| E2E-05 | Ctrl-click an unknown model in the string | error | `null` |
| E2E-06 | Rename `Comment.parent_id` in another file, re-hover | happy | Fresh result via live index |

## 13. Non-Functional Requirements

### 13.1 Security & Privacy

- The string is data, never evaluated or executed (P1). No network.
- Performance: tokenization is O(len) per string, done in pass 1; completion budgets per [E01 §8](../foundations/E01-architecture.md#8-performance-budgets).

## 14. Open Questions & Decisions

- **Decision — tokenize, never evaluate.** Keeps P1 and tolerates half-typed text.
- **Decision — columns only after `.`.** Relationship attributes are rarely valid in these kwargs.
- **OQ-SEK-1** — A diagnostic for a mention naming a missing model/column.
- **OQ-SEK-2** — Include mentions in rename and references ([F06](F06-find-references.md), [F07](F07-rename.md)).

## 15. Cross-References

- **Depends on:** [E07](../foundations/E07-data-model.md), [E30](../foundations/E30-extraction-and-indexing.md) (REQ-EXTRACT-12).
- **Related:** [F03](F03-completions.md), [F04](F04-hover.md), [F05](F05-go-to-definition.md), [F06](F06-find-references.md), [F07](F07-rename.md).

## 16. Changelog

- **2026-12-01** — REQ-SEK-01: the mention tokenizer reads Unicode identifiers (letters, digits, `_`; std Unicode alphabetic/alphanumeric classes approximate XID) with byte-column ranges, and skips quoted strings honouring backslash escapes.
- **2026-12-01** — Extraction (REQ-SEK-01) implemented: `StringKwarg.mentions` holds every identifier chain the tokenizer finds (head plus first attribute, bare heads included), whether or not the head is a model — the request-time resolution against the model index drops `and_`, `func`, `remote`, … . Content ranges are byte columns between the quotes and track lines in triple-quoted strings. Bead `njq.3` prerequisite.

- **2026-12-01** — Definition (REQ-SEK-04 / F05 REQ-DEF-12) and hover (REQ-SEK-05 / F04 REQ-HOV-13) implemented in `definition.rs` / `hover.rs`. Refinements: a mention's attribute half resolves to a column, else to a relationship of the model (then the class); `secondary="t"` resolves to the owning model, else to the Core `Table("t", …)` name range, and hover renders the model card or `Core table t — columns: a, b (models/post.py)` (last two path segments: the feature layer holds no workspace root); an unresolved head returns `null` at request time. Heads are resolved against the live index per request; models are no longer cloned out of the index. Bead `njq.3`, `95p.14`.

- **2026-12-01** — Completion (REQ-SEK-02/03, F03 REQ-CMP-17) implemented in `completion.rs`. Refinements: the `secondary` kwarg snippet is now `secondary="$1"`; a bare `secondary=` offers quoted table names, but a typed identifier (`secondary=po`) stays silent; Core table detail shows the last two path segments (`Core table post_tags (models/tables.py)`); f-strings and other prefixed strings are skipped; the own model and relationship target are found from the enclosing class and the `relationship(` line (best effort when the source does not parse). The completion handlers no longer clone models out of the index. Bead `njq.3`, `95p.14`.

- **2026-12-01** — Initial draft (REQ-SEK-01..06): string-kwarg extraction and mention tokenizer, `secondary` and `Model.attr` completion, definition and hover on mentions. Bead `njq.3`.
