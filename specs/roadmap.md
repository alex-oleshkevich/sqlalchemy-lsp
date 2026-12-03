# SQLAlchemy LSP — Roadmap

> **Status:** Living (continuously maintained)
>
> **Last updated:** 2026-12-03
>
> **Purpose:** The order we build in — milestones, foundation-first, each linked to the spec that defines it.

---

## Sequencing principle

Foundation-first: the shared infrastructure (architecture, data model, extraction/indexing, config, conventions) comes before the features that depend on it. Within a milestone, items are in dependency order. Each milestone closes only when its specs are Approved and their Definition of Done (constitution §4.6, §12.3) is met.

## M0 — Foundations

The groundwork every feature stands on.

- [ ] [E01-architecture](foundations/E01-architecture.md) — process model, two-pass pipeline, protocol conduct, performance budgets.
- [ ] [E02-folder-structure](foundations/E02-folder-structure.md) · [E03-tech-stack](foundations/E03-tech-stack.md) — module layout; crates, MSRV, MIT license.
- [ ] [E07-data-model](foundations/E07-data-model.md) — model/column/relationship/Alembic types and the workspace index.
- [ ] [E30-extraction-and-indexing](foundations/E30-extraction-and-indexing.md) — tree-sitter extraction, `Annotated`/forward-ref/base resolution.
- [ ] [E15-app-config](foundations/E15-app-config.md) · [E16-conventions](foundations/E16-conventions.md) — config + suppression; error/resilience + lint rules.
- [ ] [E17-testing](foundations/E17-testing.md) · [E29-e2e-testing](foundations/E29-e2e-testing.md) — fixtures registry, parity, protocol-conformance journeys.

## M1 — Correctness diagnostics

- [ ] [F01-orm-correctness-diagnostics](features/F01-orm-correctness-diagnostics.md) — the legacy correctness core (`SQLA-1xx`–`4xx`).

## M2 — Navigation, hover, symbols

- [ ] [F04-hover](features/F04-hover.md) · [F05-go-to-definition](features/F05-go-to-definition.md) · [F06-find-references](features/F06-find-references.md).

## M3 — Completions & signature help

- [ ] [F03-completions](features/F03-completions.md) · [F09-signature-help](features/F09-signature-help.md).

## M4 — Code actions & inlay hints

- [ ] [F11-code-actions](features/F11-code-actions.md) · [F10-inlay-hints](features/F10-inlay-hints.md) · [F07-rename](features/F07-rename.md).

## M5 — Best-practice lints

- [ ] [F02-best-practice-lints](features/F02-best-practice-lints.md) — the new `SQLA-5xx`/`6xx` rules and additions to `1xx`–`4xx`.

## M6 — Alembic

- [ ] [F13-alembic-support](features/F13-alembic-support.md) — migration diagnostics, op completions, jump-to-model.
- [ ] [F08-symbols](features/F08-symbols.md) — Alembic revision workspace symbols (find a migration by id or message).

## M7 — CLI & schema

- [ ] [F14-cli-linter](features/F14-cli-linter.md) · [F12-schema-visualization](features/F12-schema-visualization.md).

## M8 — Editor extensions & marketplace

- [ ] [F15-editor-integration](features/F15-editor-integration.md) — Zed, Helix, Neovim, VS Code + Zed marketplace submission.

## M9 — Release automation

- [ ] [F16-release-ci](features/F16-release-ci.md) — cross-compile matrix, AUR, Homebrew, version gate.

## M10 — Navigation, insight & history checks

Eleven capabilities layered on the finished M0–M9 surface (beads `sqlalchemy-lsp-njq.1`–`.11`). Extraction (E07/E30 REQ-EXTRACT-12) first, then the features that read it.

- [ ] [E30](foundations/E30-extraction-and-indexing.md) / [E07](foundations/E07-data-model.md) — `create_table` columns, `RevisionRef`s, relationship string kwargs (REQ-EXTRACT-12).
- [ ] [F17-alembic-navigation](features/F17-alembic-navigation.md) — revision definition/references/hover, `op.*` hover, `op.*` mentions in references; rename keeps skipping migrations (`njq.1`, `.4`, `.5`).
- [ ] [F21-relationship-string-expressions](features/F21-relationship-string-expressions.md) — completion/definition/hover in `secondary=`, `foreign_keys=`, … strings (`njq.3`).
- [ ] [F11-code-actions](features/F11-code-actions.md) — `source.fixAll.sqlalchemy` (`njq.2`).
- [ ] [F18-code-lens](features/F18-code-lens.md) — model and migration lenses, `workspace/codeLens/refresh` (`njq.6`).
- [ ] [F19-document-links](features/F19-document-links.md) — FK / relationship / `op.*` table links (`njq.8`).
- [ ] [F10-inlay-hints](features/F10-inlay-hints.md) — `→ db:` column names, `→ Model` in migrations (`njq.9`).
- [ ] [F12-schema-visualization](features/F12-schema-visualization.md) — `sqlalchemy.showMigrationGraph`, scoped `showSchema` (`njq.7`).
- [ ] [E01-architecture](foundations/E01-architecture.md) — `workspace/diagnostic` pull with `previousResultIds` (`njq.10`).
- [ ] [F20-model-migration-consistency](features/F20-model-migration-consistency.md) — opt-in `SQLA-I705`/`I706` ([ADR-011](decisions/ADR-011-default-off-migration-history-consistency.md)) (`njq.11`); depends on the `create_table` extraction above.

## M11 — String intelligence

SQLAlchemy and Alembic strings get the editor features identifiers already have (bead `sqlalchemy-lsp-4mm`). Shared contracts come first: migration extraction and the `query::file_sites` read model. The features that read them follow.

- [ ] [E07](foundations/E07-data-model.md) — `OpCall.column_refs` / `remote_columns` / `foreign_keys` (REQ-DATA-09b); the `query::file_sites` reference-site read model (REQ-DATA-16).
- [ ] [F22-semantic-tokens](features/F22-semantic-tokens.md) — opt-in tokens for resolved names inside strings.
- [ ] [F23-document-highlight](features/F23-document-highlight.md) — same-target highlights from a string site.
- [ ] [F24-selection-range](features/F24-selection-range.md) — expand-selection through string structure.
- [ ] [F25-type-hierarchy](features/F25-type-hierarchy.md) — opt-in model/mixin/declarative-base hierarchy.
- [ ] [F03-completions](features/F03-completions.md) — `ForeignKeyConstraint`, `op.create_foreign_key` / index / constraint column lists, `association_proxy`, `@validates`, `Mapped["…"]`, dotted relationship targets (REQ-CMP-18..24).
- [ ] [F04-hover](features/F04-hover.md) — `inherited from` and mixin `used by N models` rows (REQ-HOV-14/15).
- [ ] [F10-inlay-hints](features/F10-inlay-hints.md) — FK hints on constraints, Core tables, mixins, migrations; `create_foreign_key` columns; `association_proxy` (REQ-HINT-08..10).
- [ ] [F11-code-actions](features/F11-code-actions.md) — `Convert to attribute form` / `Convert to string form` (REQ-CA-25..27).
- [ ] [F15-editor-integration](features/F15-editor-integration.md) — `initializationOptions` `semanticTokens` / `typeHierarchy` per editor (REQ-EDIT-08).

## Future / out of current scope

Parked deliberately, not forgotten:

- **Raw-SQL linting** in `text()`/`execute()` and **schema-drift detection** — explicit Non-Goals; see [ADR-004](decisions/ADR-004-exclude-rawsql-and-drift.md).

## Cross-References

- **Related:** [01-overview](01-overview.md), [index](index.md), [constitution](constitution.md).

## Changelog

- **2026-12-03** — Added M11 (F22–F25 plus amendments to F03, F04, F10, F11, F15, E07). Bead `sqlalchemy-lsp-4mm`.
- **2026-12-01** — Added M10 (F17–F21 plus amendments to F03–F07, F10–F13, F15, E01, E07, E30). Code Lens and Document Links moved out of the parked list into [F18](features/F18-code-lens.md) and [F19](features/F19-document-links.md).
- **2026-06-18** — Moved [F08-symbols](features/F08-symbols.md) from M2 (navigation/hover/symbols) to M6 (Alembic): it is now an Alembic-revision navigation feature (find a migration by id or message), not a model-symbol feature.
- **2026-06-17** — Initial roadmap (M0–M9 + future scope).
