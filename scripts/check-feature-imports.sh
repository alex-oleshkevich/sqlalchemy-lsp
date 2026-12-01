#!/usr/bin/env bash
# E16 REQ-CONV-07/08/09: a feature module never imports a sibling feature.
# Shared helpers live in foundation modules (not listed in mod.rs as features);
# a feature may also import its own private submodule (f02 -> f02_modern).
set -euo pipefail
cd "$(dirname "$0")/.."

dir=src/features
# Modules that are not features: shared foundations features may import.
FOUNDATION_RE='^$'
mods=$(sed -nE 's/^pub mod ([a-z0-9_]+);.*/\1/p' "$dir/mod.rs")
status=0
for file in "$dir"/*.rs; do
  self=$(basename "$file" .rs)
  [ "$self" = mod ] && continue
  # Drop the in-file test module: tests may reach into siblings freely.
  body=$(awk '/^#\[cfg\(test\)\]/{exit} {print}' "$file")
  for target in $(printf '%s\n' "$body" | grep -oE '(super|crate::features)::[a-z0-9_]+' | sed -E 's/.*:://' | sort -u); do
    printf '%s\n' "$mods" | grep -qx "$target" || continue
    [ "$target" = "$self" ] && continue
    printf '%s\n' "$target" | grep -qE "$FOUNDATION_RE" && continue
    [ "$self:$target" = "f02:f02_modern" ] && continue
    echo "forbidden sibling import: $file imports features::$target" >&2
    status=1
  done
done
exit $status
