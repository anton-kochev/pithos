# ADR 0004: Use a host dialog for linked-worktree commit approval

- Date: 2026-12-05
- Status: Superseded for the shared-Git workflow by [ADR 0012](0012-repository-wide-shared-git-approval.md).
- Extends: [ADR 0002](0002-pithos-owned-commit-workflow.md)
- Decision basis: after discussing the graphical desktop prerequisite and
  a separate host terminal fallback for SSH, the user said, "Yes, add this
  to the backlog. We’ll go with a dialog window only."

## Context

Ordinary `/commit` confirmations run inside Pi. For linked worktrees, the
host must independently confirm the exact proposal before publishing to the
actual local branch. Both Pithos launch paths currently attach Docker to the
user's terminal. The container shares its input and output; another prompt
in that terminal would not by itself be a trusted host confirmation.

## Alternatives considered

- **Native host dialog.** A separate window can display and collect consent
  outside Pi's terminal without changing either launcher's terminal handling.
  It requires a supported graphical desktop session.
- **Separate host terminal review.** A second host or SSH session could review
  a pending proposal without a graphical desktop. It adds a user action and
  requires its own secure proposal association and lifecycle. Defer this.
- **Host mediation of the existing terminal.** Pithos could eventually own
  terminal input and output and temporarily take over the display for review.
  This requires substantial changes to terminal ownership, signal handling,
  resize, detach and restoration behavior. Do not add that to the initial
  delivery.

## Decision

For initial linked-worktree support, use one Pithos-owned native graphical
host dialog on a qualified macOS or Linux desktop. It replaces, rather than
supplements, the Pi commit confirmation. Ordinary clones retain their current
Pi confirmation and normal hooks.

The host must display the verified checkout, actual named branch, expected
parent, exact staged tree and complete staged file list and commit message.
Only an explicit approval of that exact host-owned proposal may proceed to
later publication. Changed inputs require fresh approval. Missing UI, decline,
cancellation or failure must refuse; there is no fallback to a container
confirmation or broader permission. Headless and SSH-only sessions without
qualified graphical UI cannot perform linked-worktree commits initially.

Defer headless approval to a separate backlog task. A separate trusted host
terminal review is a candidate, not an accepted CLI command or protocol.

## Consequences

This keeps the initial approval UI separate from Docker terminal ownership
and avoids a second confirmation. The trade-off is the desktop requirement
for linked commits. No graphical requirement is added to ordinary clones.

The choice does not establish actual UI isolation, complete display, trusted
consent, or a safe host commit operation. Qualify the dialog in both plain and
managed launches and on the supported macOS/Linux desktops, including decline,
close, cancellation, unavailable UI and changed proposals. The host-facing UI
must not be reachable through Pi's browser automation, mounted host state or
container-controlled input. The native toolkit, transport, lifecycle and exact
proposal binding remain implementation choices. Plan protection, staging
isolation, repository policy and branch/index recovery gates remain in force.

Production linked-worktree writes remain disabled until the independent GO
and release qualification in ADR 0002 are satisfied.
