<!--
  ADR — append-only. Never edit Context, Decision, or Consequences once Accepted.
  When reversed, mark Superseded and write a new ADR.
-->

# ADR-012 — `SQLA-I506` missing-repr ships off by default

> **Status:** Accepted
>
> **Date:** 2026-12-01
>
> **Supersedes:** —   ·   **Superseded by:** —   ·   **Amends:** [ADR-003](ADR-003-comprehensive-lints-defaults.md), [ADR-011](ADR-011-default-off-migration-history-consistency.md)

## Context

[ADR-003](ADR-003-comprehensive-lints-defaults.md) ships every best-practice lint ([F02](../features/F02-best-practice-lints.md)) on by default and holds back only rules that would make the defaults noise. [ADR-008](ADR-008-default-off-missing-column-comment.md) applied that test to `SQLA-I207` (missing-column-comment): exact detection, but a team-specific style opinion that fires on nearly every column of an existing schema.

`SQLA-I506` (missing-repr) is the same case one level up. It flags every model class with no `__repr__` (own, mixin, base, or `MappedAsDataclass`). A `__repr__` helps debugging, but leaving it out is not a bug, and most codebases do not write one per model. On octo, a real project with about 140 models, I506 fired on 131 of them: one information-level finding per model, which buries the correctness findings in the same run. That is the "defaults to noise, so it gets turned off entirely" failure ADR-003 warned about.

`SQLA-H107` (no-naming-convention) was reviewed alongside and does not share the problem: it fires once per declarative base (3 on octo), its advice has a correctness payoff (deterministic constraint names that Alembic can later drop or alter; see `SQLA-W704`), and F11 scaffolds the fix (REQ-CA-17).

## Decision

`SQLA-I506` (missing-repr) ships **off by default**, beside `SQLA-I207` and `SQLA-W204` as an opt-in style rule: exact detection, off for noise and opinion. It is enabled with `diagnostics.select = ["SQLA-I506"]`, the `SQLA-5xx` class token, or the `all` preset. `SQLA-H107` stays **on**.

The off-by-default set becomes `{SQLA-H414, SQLA-H416, SQLA-H602, SQLA-I207, SQLA-I506, SQLA-W204, SQLA-I705, SQLA-I706}`: eight rules.

## Consequences

- [E15](../foundations/E15-app-config.md) REQ-CFG-07 and the registry (`codes::REGISTRY`) list eight off-by-default rules; the `recommended` preset excludes `SQLA-I506`, while `all` and `SQLA-5xx` include it.
- [F02](../features/F02-best-practice-lints.md) enables 21 of its 27 rules out of the box (six off).
- Projects that keep a `__repr__` on every model opt in once in config. Everyone else gets a first run without one finding per model.
- Test harnesses no longer need to ignore `SQLA-I506` to isolate a fixture's code. `SQLA-H107` is still ignored there, since minimal fixtures set no naming convention.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep `SQLA-I506` on (ADR-003 default) | 131 of about 140 models on a real project: per-model noise from a style opinion, the I207 case again. |
| Demote to hint but keep it on | Still one finding per model in the Problems panel and in `check` output. A lower severity does not fix the volume. |
| Drop the rule | Useful to teams that do want a repr on every model, and detection is exact. Opt-in keeps that value. |
| Also turn `SQLA-H107` off | It fires once per base rather than once per model, and the advice prevents real migration pain. Its noise cost is negligible. |

## Changelog

- **2026-12-01** — Created. Amends ADR-003 (and ADR-011's seven-rule set): `SQLA-I506` joins the off-by-default set for noise/opinion reasons; `SQLA-H107` reviewed and kept on.
