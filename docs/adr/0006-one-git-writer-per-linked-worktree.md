# ADR 0006: Use one Git writer at a time in the selected linked worktree

- Date: 2026-12-06
- Status: Accepted (initial usage contract; not approval to enable host writes)
- Extends: [ADR 0005](0005-temporary-locks-for-linked-commits.md)

## Context

The user normally works in a given worktree with one tool at a time and uses the IDE to review code or run the project. During a branch switch Git can install the new index before it changes HEAD. Even if Pithos can acquire the index and ref locks, it cannot distinguish that intermediate state from intentional staging. See the [source checks and fixture results](../linked-worktree-commit-feasibility.md#finding-index-and-ref-locks-do-not-cover-a-whole-branch-switch).

## Decision

For initial linked-worktree `/commit`, finish other Git operations affecting the selected worktree before starting `/commit`. Until the attempt finishes or is cancelled, do not use another tool to stage, commit, switch branches, or change that worktree's branch or registration, even from a different checkout. The user explicitly accepted this as a **documented usage rule**, not a guarantee Pithos must enforce against every native writer.

This applies to one commit attempt, not the entire Pi session or the whole repository. An IDE may remain open for review or running the project. Other worktrees on their own branches remain usable. After the attempt ends, use ordinary Git tools in the same worktree again; no permanent ownership, wrapper or extra confirmation is required.

## Consequences and alternatives

Requiring every IDE and CLI to route its Git writes through Pithos would change how existing worktrees are used. Holding locks during staging or human review would block unrelated user activity for an unbounded time. Neither is required by this decision. The trade-off is that an overlapping writer violates the supported usage contract and might go undetected.

The rule is not a security boundary or proof of consent. Pithos must still refuse visible conflicts, verify the registered target independently, recheck the branch, parent and staging before applying the exact host-approved proposal, and require fresh approval if inputs change. Short target locks are permitted as in ADR 0005, not held through model work or review. Preserve partial staging and unrelated edits; if interruption leaves the outcome unclear, stop for reconciliation rather than deleting an uncertain lock or retrying. Ordinary clones are unchanged. Private staging, trusted host approval and crash recovery still need qualification before enablement.
