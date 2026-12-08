# ADR 0015: Establish a one-time baseline before enabling worktree trust

- Date: 2026-12-07
- Status: Accepted (upgrade requirement; implementation pending)
- Extends: [ADR 0014](0014-protect-trusted-primary-git-directory.md)

## Context

Older Pithos versions can leave running or stopped containers without the host mount records needed for worktree admission. Inspecting the current Docker context cannot establish what happened on other previously selected engines. Introducing mandatory admission tracking before migration and recovery are ready would also add new failure modes to ordinary launches.

## Decision

Before first enabling worktree trust after upgrading, require the host operator to confirm that all existing Pithos sessions have closed and their remaining containers have been removed, including those on other Docker selections, and that older Pithos launchers will no longer be used. The operator explicitly accepted this broader one-time upgrade requirement. Check actual current-engine inventory as well; do not mistake the operator's confirmation for an observed Docker removal.

Coordinate the transition with upgraded launchers. Once enabled, both ordinary and managed launchers must participate in host admission and recover outstanding records conservatively. The per-repository trust and revocation rules and the nested Git mount from ADRs 0012–0014 still apply. Any preparation-only permission must pass full enrollment before becoming usable. There is no automatic activation, ordinary launch prompt, Docker restart, removal of unrelated containers, or recurring upgrade procedure.

## Alternatives and trade-off

Attempt to reconstruct every prior Docker selection automatically, or permanently impose admission bookkeeping on ordinary launches before trust is enabled. Neither establishes the missing historical baseline without new assumptions or compatibility costs. A one-time operator-confirmed cutover makes the historical boundary explicit, at the cost of closing unrelated existing Pithos sessions once. It relies on the existing trusted host-operator boundary, not on proof of all historical container lifetimes. It does not waive checks on new admissions or uncertain cleanup.
