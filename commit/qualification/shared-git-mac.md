# Try `/commit` in a disposable linked worktree

**Historical runbook:** the Mac prototype passed with the checksum below. The development extension has since changed. Do not rerun this copy using current source files; the retained checksum identifies the previously reviewed bundle, not the next qualification build.

This tries the simpler permission model: trust Pi with the **generated** repository's Git state, and ask inside Pi before its commit tool runs. Nothing is mounted from your Pithos checkout. The probe copies reviewed workflow code into a private directory and generates `api` and `api-a` under a separate scratch directory. The linked session gets `api-a` and the real writable **fixture** `api/.git`, not `api`'s working files. Both sessions get the generated workflow bundle read-only. This is not a switch for normal Pithos sessions.

Use Mac Terminal as yourself, from the Pithos repo root, with the same local Docker Desktop and cached Pithos base image as the lifetime check. No `sudo`, pull, install, settings change, login, or API key. Both containers run without network access. The primary Pi stays open while you use the linked Pi twice. The fixture pre-stages one hunk in each checkout. To make the test repeatable offline, it fixes the proposal instead of asking a model to pick a message. The `/commit` handler reads the actual Conventional Commit skill and the existing `create_commit` implementation shows its normal Pi confirmation.

**Before starting:** your home directory (or any ancestor) must not be bound into an existing container. The new private tools, report and CID receipts must stay outside other container binds. Do not edit the fixture, run other Git commands there, or change Docker while it runs. If these conditions don't hold, stop. Don't substitute a real checkout.

Run this block in bash or zsh. It copies only the ten required files, verifies their combined checksum and starts the private copy:

```sh
(
  set -eu
  set -o pipefail
  umask 077
  tools=$(mktemp -d "$HOME/pithos-shared-tools.XXXXXXXX")
  mkdir -p "$tools/extension/src" "$tools/extension/skills/conventional-commit"
  cp commit/qualification/{shared_git_mac.py,shared_git_fixture.py,host_registration.py,host_baseline.py,fixture_ui.ts} "$tools/"
  cp commit/extension/{LICENSE,NOTICE.md} "$tools/extension/"
  cp commit/extension/src/{commit.ts,plan-state.ts} "$tools/extension/src/"
  cp commit/extension/skills/conventional-commit/SKILL.md "$tools/extension/skills/conventional-commit/"
  cd "$tools"
  sum=$(/usr/bin/shasum -a 256 shared_git_mac.py shared_git_fixture.py host_registration.py host_baseline.py fixture_ui.ts extension/src/commit.ts extension/src/plan-state.ts extension/skills/conventional-commit/SKILL.md extension/LICENSE extension/NOTICE.md | /usr/bin/shasum -a 256)
  [ "${sum%% *}" = 58a4f93e90878360963905731102e0c55a36108770e877d094ecc2c36febc8eb ] || { echo 'Checksum mismatch; stopping'; exit 1; }
  python3 -IB shared_git_mac.py
)
```

1. In the first linked Pi, type **`/commit`**. Check the dialog shows **`test: commit linked fixture hunk`** and **only `partial.txt`**. **Decline** it, wait for the cancellation message, then exit Pi (`Ctrl+D` on empty input).
2. In the second linked Pi, type **`/commit`** again. If the same message and file are shown, **approve** it. Wait for the commit result, then exit Pi. If the proposal differs, decline it instead.
3. Send `report.json` from the exact `Retained fixture and report:` directory printed at startup (`$HOME/pithos-shared-run.XXXXXXXX/report.json`, with a generated suffix). On failure, return the report and the last terminal line. If no report was written, send the last line only. Don't retry, force-remove containers, or prune. The runner retains uncertain state rather than treating a failed command as proof of removal.

A pass means the linked branch alone advanced to the expected child, tree and message; cancellation changed neither checkout's Git state; the primary retained its staged hunk and both checkouts retained their unstaged edits. The host checks the original daemon and both bind inventories. It removes the two exact containers only on the verified successful path, and leaves the generated directories as evidence. This does not qualify broker admission, concurrent Git writers, real repo hooks, or production use.
