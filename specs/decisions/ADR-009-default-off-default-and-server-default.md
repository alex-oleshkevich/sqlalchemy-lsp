<!--
  ADR — append-only. Never edit Context, Decision, or Consequences once Accepted.
  When reversed, mark Superseded and write a new ADR.
-->

# ADR-009 — `SQLA-W204` default-and-server-default ships off by default

> **Status:** Accepted
>
> **Date:** 2026-09-21
>
> **Supersedes:** —   ·   **Superseded by:** —   ·   **Amends:** [ADR-003](ADR-003-comprehensive-lints-defaults.md)

## Context

[ADR-003](ADR-003-comprehensive-lints-defaults.md) shipped every best-practice lint ([F02](../features/F02-best-practice-lints.md)) on by default except the two shaky heuristics `SQLA-H416` and `SQLA-H602`; [ADR-008](ADR-008-default-off-missing-column-comment.md) later moved `SQLA-I207` into that set for noise/opinion reasons rather than detection unreliability.

`SQLA-W204` (default-and-server-default) belongs with the latter group. It fires with perfect precision whenever a `mapped_column(...)` sets both `default=` and `server_default=` — there is no false-positive surface, only a judgment call about whether that combination is a mistake. In practice it commonly is not: setting both is a deliberate, well-known idiom for giving a column a value regardless of whether the row is inserted through the ORM or through raw SQL/another process, and teams that do this intentionally do not want a warning on every occurrence. The rule remains useful for teams who want to be alerted to the combination, but it is not something every user wants on by default.

## Decision

`SQLA-W204` (default-and-server-default) ships **off by default**, joining `SQLA-H416`, `SQLA-H602`, and `SQLA-I207` in the off-by-default set. The `recommended` preset ([E15 REQ-CFG-07](../foundations/E15-app-config.md)) enables every F02 rule except these four; the `all` preset, or an explicit `SQLA-W204` in `diagnostics.select`, still includes it.

## Consequences

The off-by-default set grows from three rules to four. Teams that intentionally set both `default` and `server_default` no longer see an unsolicited warning on a pattern they chose deliberately; teams that want the rule enforced opt in via `select`. ADR-003's core policy is unchanged; this only moves one more rule across the on/off line.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep `SQLA-W204` on by default (per ADR-003) | It fires on a legitimate, intentional pattern (defensive dual defaults for ORM and raw-SQL inserts), not just on mistakes — the same "opinion, not bug" shape as `SQLA-I207`. |
| Drop `SQLA-W204` entirely | Detection is cheap and exact, and the rule is genuinely useful for teams who never intend to set both. Off-by-default keeps the value without the noise. |

## Changelog

- **2026-09-21** — Created. Amends ADR-003: `SQLA-W204` joins the off-by-default set for noise/opinion reasons (not heuristic instability).
