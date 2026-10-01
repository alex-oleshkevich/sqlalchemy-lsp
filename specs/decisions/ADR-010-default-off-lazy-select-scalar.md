<!--
  ADR — append-only. Never edit Context, Decision, or Consequences once Accepted.
  When reversed, mark Superseded and write a new ADR.
-->

# ADR-010 — `SQLA-H414` lazy-select-scalar ships off by default

> **Status:** Accepted
>
> **Date:** 2026-09-30
>
> **Supersedes:** —   ·   **Superseded by:** —   ·   **Amends:** [ADR-003](ADR-003-comprehensive-lints-defaults.md), [ADR-009](ADR-009-default-off-default-and-server-default.md)

## Context

`SQLA-H414` fires on every scalar (many-to-one) relationship that leaves `lazy` at its default of `select`, and suggests `lazy="joined"`. The rule reads only the `lazy=` argument on the relationship. It cannot see how the project actually loads data, so it fires on code bases that already choose loaders explicitly per query with `options(selectinload(...))`, and on async code where a lazy load raises and `lazy="raise"` or explicit options are the deliberate convention. There the advice is noise, and `joined` is often the wrong direction.

[F14 REQ-CLI-10](../features/F14-cli-linter.md) makes `check` exit `1` on any finding, hints included, to match ruff. A rule that fires on every many-to-one relationship therefore fails the hook on projects with no defect. The rule's own spec already calls it "a performance opinion a team may well `ignore` wholesale".

## Decision

`SQLA-H414` ships **off by default**, joining `SQLA-H416`, `SQLA-H602`, `SQLA-I207`, and `SQLA-W204`. The `recommended` preset enables every F02 rule except these five; the `all` preset, or an explicit `SQLA-H414` in `diagnostics.select`, still includes it. The exit-code contract is unchanged: a hint still counts as a finding when the rule is enabled.

## Consequences

The off-by-default set grows from four rules to five. Projects that load eagerly per query no longer see a hint on each relationship; teams that want the nudge opt in through `select`. The third reason to ship a rule off, after "unreliable heuristic" and "deliberate idiom", is "advice depends on workload the rule cannot see".

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Make hints non-gating for the exit code | Breaks ruff parity and REQ-CLI-10; teams scope the gate with `select`/`ignore`, not severity. |
| Detect `options()` or async usage and stay silent | Loader choice lives at query sites across the workspace; correlating them with relationship definitions is the same hard heuristic that keeps `SQLA-H416` off. |
| Keep it on and tell users to `ignore` it | Every new project starts with a failing hook and a rule whose advice may be wrong for it. |

## Changelog

- **2026-09-30** — Created. Amends ADR-003 and ADR-009: `SQLA-H414` joins the off-by-default set.
