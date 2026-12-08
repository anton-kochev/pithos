# ADR 0007: Remember approved primary repositories on the host

- Date: 2026-12-06
- Status: Accepted (repository selection; not permission to enable linked commits)
- Extends: [ADR 0002](0002-pithos-owned-commit-workflow.md)

## Context

Starting Pithos in `api-a` selects a checkout, not the external repository that holds its Git history. A linked checkout's `.git` file can name another host path. Following it before establishing permission would let project data choose what the host reads. The commit dialog comes later: Pi needs a private staging view before it can propose the exact commit.

## Decision

The operator can approve a primary checkout once on the host. Pithos remembers that repository outside project and container state. Starting plain Pithos or managed Pi in a linked worktree needs no extra launch argument. On each use, the host must verify that the approval is current, the primary is still the approved repository and its registration and the selected checkout point to each other. Missing, stale, ambiguous or revoked approval grants nothing. Do not silently adopt a replacement repository.

Approval is revocable. It permits preparing the selected worktree's private Git view, not mounting the primary checkout, copying unrelated worktrees, granting broker privileges, or writing to Git. The one host confirmation for an exact commit remains separate. Neither `.pithos`, Pi input nor a container process may create or update an approval.

The user rejected a per-launch `--linked-repo` argument and chose remembered host approval instead. This decision does not choose a command name, on-disk format or production storage location.

## Alternatives and trade-off

A one-run host argument would leave no persistent permission, but would change how the user starts Pithos. Automatically trusting a `.git` pointer or the Docker workspace grant would keep the command short at the cost of the required permission boundary. Remembering the repository keeps the existing launch commands; Pithos must now protect durable host state, support revocation and refuse when it cannot establish identity or isolation. Forgetting a repository cannot recall data already copied into a session. Production use remains gated on launcher, mount, consent and recovery qualification.
