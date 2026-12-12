# ADR 0005: Remove the managed broker and keep Pithos a small launcher

- Date: 2026-12-12
- Status: Accepted

## Context

Pithos is meant to be a small launcher around Docker and Pi. It grew from about
6.5k to about 37k lines of Rust. Most of the growth was the experimental
managed broker (`--broker=status|workspace`), its managed Docker layer, and the
browser relay work around it. The broker was opt-in and experimental, and only
used that way. Yet it shaped most of the code, the tests and every change near
launch.

ADR 0004 mentions "the managed broker launcher". That launcher no longer exists.

## Decision

- **Remove the broker.** `--broker=status` and `--broker=workspace` are gone,
  along with the host-side broker, managed Docker (`src/docker/managed/`),
  broker identity images and the broker Pi extension. `--broker` now gets the
  generic unknown-flag error.
- **Remove what only the broker offered.** The app tools (`pithos_app_build`,
  `pithos_app_run` and the rest) and the run-scoped Postgres service are gone.
- **Remove the broker-only `.pithos` keys.** `postgres:` and `env:` only ever
  worked under the broker. A launch with either now fails with
  ".pithos {key}: was removed with broker mode; delete the block".
- **Keep the browser on the plain path.** `--browser` (headless sidecar) and
  `--browser=host` (a dedicated Chrome on macOS) stay, for plain launches only.
- **Keep everything else a plain launch needs:** the host guard, web search,
  sessions and worktree trust.

The result: `src/` went from about 37k to about 19.7k lines, and the test
suite runs about 8.7 times faster.

### Why each remaining subsystem exists

- `cli`: parses arguments and runs each command (`run`, `build`, `info`,
  `clean`, `sessions`, `worktree` and the rest).
- `config`: loads and checks `.pithos`, and refuses removed keys with a
  migration hint.
- `docker`: everything that talks to Docker.
  - `run`: starts the Pi or command container with its mounts and services.
  - `build`, `image`, `versions`: build the project image, find a cached one by
    fingerprint, and read toolchain versions from it.
  - `daemon`: checks the Docker daemon answers before work starts.
  - `host_guard`: keeps Pi's containers off the host's own services.
  - `home_lease`: leaves a marker while a run uses the home volume. It only
    takes a shared lock and blocks nothing now that the broker is gone; it is
    a candidate for removal.
  - `workspace`: mounts the project at the same path it has on the host.
- `browser` (with `browser/host`): the optional headless sidecar and the macOS
  real-Chrome relay, with its bridge, gateway and egress filter.
- `lifecycle`: shutdown requests and supervision of child processes, so
  services stop when the run ends.
- `sessions`: stores Pi transcripts in the project and migrates old volume
  history.
- `web_search`: host-owned search, so a run gets a per-run token, never the
  provider key.
- `clipboard_bridge`: pastes host screenshots into Pi.
- `worktree_trust`: opt-in shared Git for linked worktrees (ADR 0004).
- `dockerfile`, `embed`, `fingerprint`, `extensions`, `output`, `project`:
  generate the Dockerfile, embed installers and scripts, hash build inputs,
  write the Pi extension manifest, style output, and derive the image tag
  from the project path.

## Alternatives and trade-off

- **Shrink the broker:** drop its dead modules and simplify the journal. Less
  code, but still a second launch path with its own Docker layer to keep in
  step with the plain one.
- **Keep workspace mode only:** keeps the app tools and Postgres, but most of
  the broker's machinery comes with it.
- **Port `env:` and `postgres:` to the plain path:** keeps the config working,
  but re-adds service lifecycle and env handling to the plain launcher. Not
  worth it without a real user asking.

The trade-off: users lose the app tools and the per-run database. Docker
operations that Pi needs are no longer run by a locked-down host broker, so
there is less isolation for them. Pi can still run services inside its own
container.
