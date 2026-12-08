# ADR 0016: Use the login home for account-wide worktree admission

- Date: 2026-12-07
- Status: Accepted (account-home prerequisite; active admission implementation pending)
- Extends: [ADR 0015](0015-one-time-worktree-admission-upgrade.md)

## Context

All Pithos launchers on the host must share one transition and admission namespace, even when a caller overrides `HOME` or chooses another Docker context. A lock under process `HOME` cannot coordinate those callers. The effective OS account record supplies a stable home independent of those choices. Review found that this introduces a prerequisite even for otherwise usable ordinary launches using an alternate `HOME`.

## Decision

The operator explicitly accepted requiring a usable login home for Pithos on Linux and macOS, even with a `HOME` override. The effective account's canonical home must exist, be readable, belong to that account, and not be group- or other-writable. Report this prerequisite clearly rather than falling back to a different lock namespace. Keep the account identity, canonical home and lock location stable during activation and active admission.

Use a direct private child of that home for account-wide admission, independent of dotfiles configuration. Inactive launches do not require `.config` or strict approval-store ancestor permissions; activation and active admission require the stronger stable trusted-ancestor checks. Existing process-HOME settings for other features are unchanged. Preparation-only permissions remain inactive and require explicit full enrollment before use.

## Alternatives and trade-off

A process-HOME lock would preserve unusual account layouts but could split admission across callers. Runtime-only or temporary state may disappear while Docker containers survive. The login home provides one persistent account scope without extra software or recurring setup. The trade-off is refusal of accounts with missing, unreadable or unsuitable login homes, even if process HOME is otherwise usable.
