# ADR 0003: Use a coordinated commit workflow cutover

- Date: 2026-12-04
- Status: Accepted
- Extends: [ADR 0002](0002-pithos-owned-commit-workflow.md), which remains the
  ownership and permission-boundary decision.
- Decision basis: the user said, "Forget about backward compatibility for
  this work. I am the only user as of today."

## Context

The transferred local commit workflow is ready to integrate into Pithos.
Older Guild and Atlas versions may still register the same command, tool and
skill. Automatic arbitration between old and new owners across Pi's resource
selection and reload lifecycle would require additional integration work not
needed for the sole user's one-time upgrade.

## Alternatives considered

- Automatically retain or replace legacy owners. This would preserve more
  mixed-version combinations but needs a stronger native Pi resource
  selection contract and substantially more migration testing.
- Add another Pi loader patch. This would expand the runtime maintenance
  burden for a temporary ownership transition.
- Coordinate the Pithos and Guild update once, with no support for mixed
  old/new workflow owners.

## Decision

Use the coordinated update. New Pithos owns the complete commit workflow
when Guild is absent or has removed its commit resources. Older Guild or
Atlas versions that still own those resources must be upgraded, removed or
disabled before using the new Pithos workflow. Old Pithos with migrated
Guild is also unsupported for confirmed commits. Do not implement automatic
legacy ownership selection, compatibility shims or a new Pi loader patch.

Ship the Pithos resources through normal Pi resource discovery, independently
of the broker grant. Keep Pi's native resource and tool selection, Plan
protection, reload/resume and ordinary clone behavior. The one-time upgrade
may change the affected package pins explicitly; do not silently rewrite
user settings or remove unrelated resources to repair incompatible setups.

## Consequences

The migration can proceed without waiting for a new Pi API. It still needs
actual bundle, launcher and workflow verification, including a migrated
Guild or no Guild, and the supported ordinary/managed launch paths. Document
the breaking upgrade requirement and coordinate releases separately; this
decision does not authorize a release or an installed-package change.

The trade-off is that unsupported mixed-version installations must be fixed
by the user instead of continuing to work automatically. The current single
user accepts that cost to avoid temporary compatibility machinery.

This does not change the approved linked-worktree outcome, confirmation,
staging isolation, repository-policy or recovery requirements. The host-write
GO gate remains independent and unresolved.
