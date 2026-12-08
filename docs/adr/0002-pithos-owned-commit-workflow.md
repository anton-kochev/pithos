# ADR 0002: Pithos owns the confirmed commit workflow

- Date: 2026-12-04
- Status: Accepted for ownership; linked-worktree publication and approval superseded by [ADR 0012](0012-repository-wide-shared-git-approval.md) for repositories with explicit writable approval.
- Supersedes: [ADR 0001](0001-linked-worktree-commits.md), changing the owner
  of the commit workflow. Its local-branch outcome and permission boundary
  remain in force.
- Decision basis: the user proposed moving `/commit` and `create_commit`
  from Guild to Pithos and confirmed that support for standalone Pi
  installations does not matter right now.

## Context

ADR 0001 retained Guild's confirmed commit workflow while assigning linked
worktree publication to Pithos. This would split the commit behavior across
independently released packages even though the linked-worktree operation is
specific to Pithos's host/container boundary.

Guild's delegation, role, review and development-practice features do not
need to own Git commits. Pithos already has a pattern for shipping its own
Pi extensions, and it owns the host resources needed to commit safely from
linked worktrees.

## Alternatives considered

- **Keep the workflow in Guild.** This preserves standalone Pi support, but
  each linked-worktree feature or protocol change needs coordination across
  Pithos and Guild releases.
- **Extract a separate standalone commit package.** This gives the workflow
  a focused owner and preserves standalone use. It introduces another
  package and release contract for a use case that is not required now.
- **Make the workflow a Pithos feature.** This puts the Pi client and host
  behavior under one release owner. Standalone Guild installations will no
  longer provide the confirmed commit workflow after the migration.

## Decision

Move the complete confirmed commit workflow from Guild into a dedicated Pi
extension bundled and versioned with Pithos. This includes `/commit`,
`create_commit`, the Conventional Commit skill, scope selection, approval
and cancellation safeguards, and the relevant tests. Do not reimplement the
whole Pi workflow in Rust simply to move ownership.

Expose one command and one commit tool in Pithos Pi sessions, independently
of the Docker broker grant. Guild is not a prerequisite for this feature.
Raw container commands and service containers do not gain a host Git writer.

Preserve the existing user-facing command, tool, staging rules and mandatory
interactive confirmation:

- Ordinary clones continue to stage and commit locally with their existing
  confirmation inside Pi, including normal repository policy.
- Linked worktrees stage privately, including private Git objects, and use
  a single Pithos-owned host approval for the exact commit. Pithos publishes
  only to the verified local branch, subject to the feasibility gate below.
  The host approval replaces the in-container commit confirmation, rather
  than adding a second confirmation. The UI and transport were not settled
  by this record; [ADR 0004](0004-host-dialog-for-linked-commit-approval.md)
  selects a native host dialog for the initial UI.

Standalone `/commit` and `create_commit` outside Pithos are not requirements
for this direction. Do not introduce another package just to retain that
use case. Revisit it in a separate decision if the need returns.

## Consequences and guardrails

The one-time migration must remove the legacy command, tool and skill
registrations from Guild and arrange for exactly one active owner. Do not
rely on extension load order to resolve collisions with older Guild or
Atlas versions. Verify ordinary clone behavior and document the compatible
upgrade path and loss of the standalone feature before release. Once the
migration is complete, Pithos's Git integration does not need to follow
Guild's release schedule. [ADR 0003](0003-coordinated-commit-workflow-cutover.md)
clarifies that the one-time cutover need not support older workflow owners.

Moving the extension does not make a container-reported approval trusted.
The host must still establish independent consent for the verified worktree,
actual branch, expected parent, exact staged tree and message. A change to
any of these requires fresh approval. Preserve partial staging and unrelated
working changes. Do not expose writable shared Git metadata, general host
commands, implicit Git permission from `--broker=workspace`, or execution
of repository-supplied code on the host.

The [feasibility work](../linked-worktree-commit-feasibility.md) must still
prove stable private staging, independent host approval, and safe recovery
when publication and index settlement are interrupted. No host write
capability may be enabled before these gates pass for both plain Pi and
managed Pi on the supported platforms. Transport, host authorization,
filesystem layout, recovery protocol and repository-policy compatibility
remain open implementation choices.

This supersedes the Guild/Pithos ownership split in published linked-worktree
plan revision 12. It does not change the safety requirements or approve the
separate Pi home naming and remembered broker-default proposals.
