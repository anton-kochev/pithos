# ADR 0017: Re-scope linked-worktree delivery before expanding admission

- Date: 2026-12-09
- Status: Accepted (scope reassessment only)
- Related: [ADR 0002](0002-pithos-owned-commit-workflow.md), [ADR 0008](0008-keep-the-existing-primary-checkout.md), [ADR 0012](0012-repository-wide-shared-git-approval.md), and [ADR 0014](0014-protect-trusted-primary-git-directory.md)

## Context

The requested outcome is concurrent work in the existing primary checkout and
its linked worktrees, with the usual confirmed `/commit` writing directly to
each local branch. Implementation has expanded into account-wide admission,
host control-path protection, and durable recovery across Docker clients and
resource lifetimes. Production linked-worktree activation remains disabled.

The operator agreed that this scope is disproportionate to the immediate
workflow and that delivery should be reconsidered before expanding it further.

## Decision

Pause further expansion of the general admission and recovery system while
re-scoping linked-worktree support. Retain the Pithos-owned confirmed commit
workflow as an independently useful change.

Evaluate the narrowest supported scenario that preserves concurrent primary
and linked sessions. State its environment, usage restrictions, and safety and
recovery guarantees explicitly, then prove the agreed scenario end to end
before adding more infrastructure. Existing code and qualification evidence
remain available for selective reuse; their size does not oblige us to finish
the current architecture.

This decision does not choose a replacement permission boundary, enable shared
Git mounts, or authorize discarding the working changes. Existing permission
and mount guarantees remain in force until a separately agreed replacement ADR
identifies and supersedes the affected decisions.

## Alternatives and trade-off

Continuing the general admission implementation would pursue the broader
guarantees but retain its delivery and maintenance cost. Discarding all work
would also lose the useful commit migration and verified building blocks.
Removing checks without changing the contract would silently weaken existing
guarantees.

Re-scoping pauses implementation progress and may require narrower platform
support or explicit operational restrictions. Those choices must be weighed
against the actual workflow before committing to another implementation.
