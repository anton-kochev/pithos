# Mac qualification: protect the location of a shared Git directory

This is a new, noninteractive check for [ADR 0014](../../docs/adr/0014-protect-trusted-primary-git-directory.md). It does not repeat the successful Pi commit prototype. It tests exactly one new Docker Desktop behavior using generated dummy files, not real Git metadata or a user repository.

The primary container receives a writable workspace and a second writable bind of its dummy `.git` child. The fixed guest checks that relocating that child returns `EBUSY`, then writes and atomically publishes an ordinary marker *inside* `.git`. While primary is still running, a linked-only container receives a different workspace and the shared `.git` bind, reads the marker and writes back. The host checks the directory identities, both writes, the unrelated primary working file and configured/effective mount inventories. Both containers exit and are removed by their exact IDs on the original daemon.

## Before running

Use the actual Mac terminal as yourself, with existing Python 3 and local Docker Desktop. No sudo, software installation, network, image pulls, credentials, repository trust command or live checkout bind is used. The exact previously qualified cached image is pinned; stop if it is unavailable.

Review both Python files on the host. The fresh private tools and fixture/report directories must be outside every outstanding container bind, including a broad bind of your home or an ancestor. If you cannot establish that they are outside those mounts, stop. An unrelated project session whose mounts do not overlap can stay open. Do not reuse an old tools directory with bytecode or other files.

From the Pithos source checkout on the host:

```sh
(
  set -e
  umask 077
  tools=$(mktemp -d "$HOME/pithos-nested-tools.XXXXXXXX")
  chmod 700 "$tools"
  cp commit/qualification/nested_git_mac.py commit/qualification/shared_git_mac.py "$tools/"
  cd "$tools"
  printf '%s  %s\n' \
    59bad7aecbc61beb5f052587d6d4e651e7e31f2dd3dfb6bd6b3074d1c04ff8f1 nested_git_mac.py \
    c9336c625b6a03d6ac49e52f9f9431c41e0e43f7036cf9cbc1d9194f8bb66287 shared_git_mac.py \
    | shasum -a 256 -c -
  env -u DOCKER_HOST -u DOCKER_CONTEXT python3 -I "$tools/nested_git_mac.py"
)
```

Do not execute if any checksum differs. The runner uses only the fixed Docker Desktop executable and local socket, rechecks the daemon before/after commands, uses a private empty Docker CLI config, and will not remove an uncertain container.

Paste the final terminal line, printed fixture path (if any) and complete retained `report.json` if it exists. If the run says incomplete, that takes precedence over any conflicting report. Do not retry or delete uncertain state; retain the available report and exact IDs for review. A successful report establishes only the nested dummy mount behavior and two-way marker visibility on that Mac. It does not qualify Git itself, the production launchers, host admission coordination, or all possible operations on shared Git contents.
