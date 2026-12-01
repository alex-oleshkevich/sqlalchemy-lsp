# ADR-011 — Model↔migration-history checks ship off by default

> **Status:** Accepted
>
> **Date:** 2026-12-01
>
> **Supersedes:** —   ·   **Superseded by:** —   ·   **Amends:** [ADR-003](ADR-003-comprehensive-lints-defaults.md), [ADR-010](ADR-010-default-off-lazy-select-scalar.md)

## Context

[F20](../features/F20-model-migration-consistency.md) adds two static rules that compare model classes with the text of the migration history: `SQLA-I705` (a model table no migration creates) and `SQLA-I706` (a model column no migration creates). They catch the commonest migration omission — a model edited without a matching `alembic revision`. They also sit close to a line the project drew in [ADR-004](ADR-004-exclude-rawsql-and-drift.md): schema-drift detection against a live database is out of scope.

Two questions needed an explicit answer. Is this drift detection? And should it be on by default under [ADR-003](ADR-003-comprehensive-lints-defaults.md)'s default-on policy?

## Decision

1. **It is not drift detection.** ADR-004 excludes comparing models with a *live database*, because that needs a connection, credentials and runtime state, breaking P1. The F20 rules read only source text already in the workspace — the models and the literal arguments of `op.*` calls — and say nothing about any database's state. They parse no SQL, generate no migrations, and open no socket. ADR-004 stands unchanged.
2. **Both rules ship off by default.** The check is a heuristic over *scripts*: a migration can create a column through helper code, raw SQL, or `create_all` that the syntax tree cannot see, and teams that squash, hand-write, or never migrate some tables would see persistent false positives. Per P4 the rules are information-level (`I`), emit nothing whenever the history is not fully readable ([F20 REQ-MMC-05](../features/F20-model-migration-consistency.md#53-silence-conditions)), and are enabled with `diagnostics.select`.

The off-by-default set becomes `{SQLA-H414, SQLA-H416, SQLA-H602, SQLA-I207, SQLA-W204, SQLA-I705, SQLA-I706}` — seven rules. `SQLA-I705`/`I706` are *opt-in analyses*: off for a distinct reason from the preview heuristics (`H416`, `H602`) and the opt-in style rules (`I207`, `W204`) — their detection is exact over what is readable, but their *premise* (the migration scripts are the whole truth about the schema) does not hold in every project.

## Consequences

- [E15](../foundations/E15-app-config.md) REQ-CFG-07 and the registry (`codes::REGISTRY`) list seven off-by-default rules; the `recommended` preset excludes them, `all` and `SQLA-7xx` include them.
- No code action writes a migration; autogeneration remains out of scope ([ADR-004](ADR-004-exclude-rawsql-and-drift.md)).
- Users who want a live-database comparison still reach for `alembic check` or Atlas — unchanged.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Default-on at info | False positives on squashed, hand-written, or model-less histories would erode trust in the whole `7xx` class (P4). |
| Do not build it | The omitted-migration bug is common and the signal is already in the index; an opt-in costs nothing for others. |
| Replay migrations to a final schema | Approximates a database; heavier, and edges toward the drift detection ADR-004 rejects. |

## Changelog

- **2026-12-01** — Created.
