# ADR 0004: Opt-in shared Git for linked worktrees under a stable-path contract

- Date: 2026-12-09
- Status: Accepted
- Supersedes: the linked-worktree parts of [ADR 0001](0001-linked-worktree-commits.md)
  and [ADR 0002](0002-pithos-owned-commit-workflow.md): private staging,
  host-side publication, a host approval dialog, and the ban on a writable
  shared Git mount. Pithos's ownership of `/commit` from ADR 0002 stands.

## Context

The goal is to run Pi in the primary checkout and its linked worktrees at the
same time, and have the usual `/commit` confirmation land the commit directly
on each worktree's local branch.

A linked worktree keeps its Git metadata in the primary's `.git`, outside the
mounted workspace, so Git doesn't work inside its container. The earlier plan
avoided mounting that directory with private staging, a host commit publisher,
account-wide mount admission, and crash recovery across Docker clients. That
grew to tens of thousands of lines without shipping. A primary Pi session
already has the same `.git` writable inside its workspace, so the extra
protection bought little. The full history is kept under the git tag
`archive/worktree-admission`.

## Decision

- **Opt-in per repository.** `pithos worktree trust`, run in an interactive
  terminal from the primary checkout, saves permission for that repository and
  all its current and future registered worktrees. `pithos worktree untrust`
  revokes it for future launches. Ordinary launches never prompt.
- **What a trusted launch gets.** A Pi launch from a registered linked worktree
  of a trusted repository bind-mounts the primary's `.git` read-write at its
  host path and tells `/commit` the expected layout. Raw commands and the
  managed broker launcher get nothing extra.
- **What authorizes it.** Only the saved host record. The worktree's `.git`
  pointer must match Git's own registration back-link and the record's saved
  directory identities, or no mount is added. A moved or replaced repository
  is refused until trusted again. No Git or repository code runs on the host.
- **Confirmation is unchanged.** The existing in-Pi `/commit` confirmation is
  the only approval. It also shows the target branch for linked worktrees.
  One writer per commit is a usage rule, not something Pithos enforces.
- **Stable paths are the operator's job.** Keep the primary checkout, its
  `.git`, the worktree, and their parent directories in place while a
  participating session starts or its container exists. Pithos checks them
  before launch; it does not detect or contain a path swapped afterwards.

## Alternatives and trade-off

- **Private staging plus host publication:** narrower authority, but needed a
  trusted host dialog, index recovery and lifetime tracking. Too much code for
  this workflow.
- **Independent clones:** no shared metadata, but the commit lands in another
  repository and needs a second step.
- **Mount whatever `.git` points to:** lets repository content choose a host
  mount. Rejected.

The trade-off: Pi sessions in a trusted repository's worktrees can change any
branch, hook or config in the shared Git directory, not only through `/commit`.
The trust prompt says so.
