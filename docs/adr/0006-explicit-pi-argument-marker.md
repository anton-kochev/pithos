# ADR 0006: Pi arguments need an explicit `--pi`

- Date: 2026-12-12
- Status: Accepted

## Context

Pithos used to forward any flag it did not own to Pi. So a typo such as
`pithos --rebiuld` silently launched Pi with the typo instead of rebuilding.
Removed Pithos flags had the same problem: each one needed its own special
case, or it would quietly reach Pi as well.

## Decision

- **Pi arguments go after `--pi`.** Everything after it is passed to Pi
  unchanged, even names Pithos uses itself. `pithos --continue` becomes
  `pithos --pi --continue`.
- **Unknown flags before `--pi` or `--` are errors.** Pithos prints
  "unknown flag: X" and exits with code 2.
- **Container commands are unchanged.** `--` and bare positionals still start
  a container command.

## Alternatives and trade-off

- **Keep implicit forwarding:** the usual wrapper style, like
  `docker run IMAGE args`. Shorter to type, but typos and removed flags fail
  silently.

The trade-off: everyday commands are longer, for example
`pithos --pi --continue`.
