# ADR 0010: Require no separate install for worktree support

- Date: 2026-12-07
- Status: Accepted (installation requirement only)
- Extends: [ADR 0008](0008-keep-the-existing-primary-checkout.md)

## Context and decision

The operator explicitly declined installing anything else to use Pithos. Keep worktree support within the existing Pithos, OS and Docker setup. Pithos may ship its own code as part of its normal distribution. Do not require a separate macFUSE install, even just for users of this feature. Do not ask the operator to install it to qualify a route we would not ship.

## Alternatives and trade-off

A separately installed filesystem runtime could save development work, but would add a machine-wide prerequisite. Using only existing components or Pithos-owned code leaves Pithos responsible for proving the live view is correct. If we cannot do that, leave the feature unavailable rather than exposing the primary's real `.git` or substituting a synchronized copy. This decision selects no filesystem backend and grants no host access.
