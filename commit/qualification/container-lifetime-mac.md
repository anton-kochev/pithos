# Docker Desktop: stopped is not removed

Run in **Mac Terminal**, as yourself, with Docker Desktop already running. No `sudo`, pull, install, settings change or Pithos launch. The runner needs Python 3, the standard `/Applications/Docker.app` CLI, the `~/.docker/run/docker.sock` socket and the previously identified cached base image (`sha256:7432fc97139b94e35be4f5c3b75cc15424d251a446c7969edc2da7ff98c9da5d`). If any is missing, stop; don't substitute a different image or daemon. Run without `DOCKER_CONTEXT` or `DOCKER_HOST` overrides.

Use a home directory whose `pithos-lifetime-tools.*` and `pithos-lifetime-run.*` children are outside **all existing container binds**. If another container mounts your home or an ancestor, or you can't establish this, stop. The probe itself uses **zero mounts**. Its fresh private directory contains an empty Docker CLI config, the full-ID receipt and `report.json`. Leave the fixture alone while the check runs. Don't change or restart Docker Desktop partway through.

From the Pithos repo root, copy only the runner, compare its checksum to the independently supplied digest, then run that copy. The subshell stops before execution if the checksum differs:

```sh
(
  set -eu
  tools=$(mktemp -d "$HOME/pithos-lifetime-tools.XXXXXXXX")
  cp commit/qualification/container_lifetime.py "$tools/"
  cd "$tools"
  printf '%s  %s\n' 113d272fa8647b5dd7c9b516e89e9bd62c8f45a407e14b0c9c05478fbe3a9c81 container_lifetime.py | /usr/bin/shasum -a 256 -c -
  python3 -I container_lifetime.py
)
```

The check creates one container (no network, read-only root, no mounts, no automatic restart or removal). Its only program is `/bin/echo` with a random marker. It runs twice by the same full ID. After each exit the runner checks the state and requires the complete `--all` listing to contain exactly that ID. It removes that ID once without force, then requires an empty full-ID listing. Each command in this sequence is bracketed by daemon identity checks. This is a point-in-time check under ADR 0011, not fencing against a daemon changing away and back.

Please return **the printed run directory's `report.json`**, even on failure. If Python stops before it writes a report, return the last terminal line and any printed fixture path instead. On an uncertain result leave the fixture and any remaining container untouched for diagnosis; don't retry, force-remove, remove by name or prune. The check never decides that an absent name or failed command means a container was removed. It does not test either Pithos launcher, writer drain, SMB, checkout visibility or commit authority.
