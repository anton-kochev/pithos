# ADR 0007: Keep Pithos over external Pi sandboxes and spike Lima for nested Docker

- Date: 2026-12-17
- Status: Accepted

## Context

Pi's [isolation guide](https://docs.pi.dev/latest/containerization) documents
four ways to isolate Pi: plain Docker, Docker Sandboxes (`sbx`), NVIDIA
OpenShell, and the Gondolin micro-VM extension. We compared all four against
how Pithos works today to decide whether to abandon Pithos, borrow ideas from
them, or adopt a micro-VM backend.

Pithos today is two things together: a Docker sandbox and a Pi
dev-environment launcher (~19.7k lines of Rust after
[ADR 0005](0005-remove-managed-broker.md) removed the managed broker). It gives
us declarative `.pithos` toolchains (`.NET`, Node, Rust, Go, `extras.apt`),
fingerprinted image builds, `pi.extensions` reconcile and prune, the patched
Guild background runtime, same-absolute-path host mounts, host-owned web
search, macOS clipboard screenshots, `--browser=headless|host`, `--tmux`,
project-local `.pi/sessions/`, and opt-in linked-worktree commits
([ADR 0004](0004-opt-in-shared-git-for-linked-worktrees.md)).

The comparison surfaced four real gaps in Pithos's current isolation boundary:

- **Credentials inside the container:** Pi's provider credentials
  (`~/.pi/agent/auth.json`) and GitHub tokens live in the container volume,
  where prompt-injected code can read them. Only web search keys stay on the
  host.
- **Unrestricted outbound network:** `host_guard` blocks services on the host
  machine itself, but the internet and other machines on the local network stay
  reachable.
- **Live read-write workspace mounts only:** There is no opt-in clone/isolated
  workspace mode, so a command inside Pi can modify `.git/hooks`, `Makefile`,
  or `package.json` scripts that later run on the host.
- **No safe nested Docker / Testcontainers:** Removing the managed broker in
  ADR 0005 left no isolated way for Pi to run `docker`, `docker compose`, or
  Testcontainers during integration tests.

Inspecting the running container and `src/` also showed a minor baseline gap:
the browser sidecar (`src/browser/mod.rs`) and `host_guard` helpers
(`src/docker/host_guard.rs`) already pass `--cap-drop=ALL` and
`--security-opt=no-new-privileges`, while the main Pi container runs with
default Docker bounding capabilities (`NoNewPrivs: 0`). The generated
Dockerfile also omits `--ignore-scripts` on Pi's `npm install` (unlike the
browser client layer in `src/dockerfile.rs`).

## Decision

- **Keep Pithos.** Do not abandon Pithos for any of the four options in Pi's
  isolation guide. None of them replace Pithos's declarative toolchains,
  extension management, Guild runtime, clipboard/host-browser bridges, or
  worktree commit workflow without material regressions.
- **Close security gaps incrementally on Pithos.** Track the following ideas as
  separate, individually gated roadmap increments (not yet approved for
  implementation):
  - **Increment 2 — Container baseline hardening:** `--cap-drop=ALL`,
    `no-new-privileges`, blocking RFC1918/link-local/metadata ranges in
    `host_guard`, and evaluating `--ignore-scripts` for Pi install.
  - **Increment 3 — Optional `--clone` workspace mode:** mount the host repo
    read-only, clone inside the container, and review/fetch commits back.
  - **Increment 4 — Host-proxied LLM and GitHub credentials:** extend the
    host-broker pattern already used for web search (OAuth `/login` flows
    scoped carefully).
  - **Increment 5 — Optional deny-by-default outbound egress:** domain
    allowlist via a host proxy with `iptables` blocking direct outbound
    traffic.
  - **Increment 6 — Opt-in Lima micro-VM backend in Rust + follow-up ADR
    0008:** gated on the manual Lima spike passing (including host-side
    network isolation) and separate approval.
- **Explore Lima first for nested Docker / Testcontainers, via a cheap manual
  spike.** Before writing any Rust backend code, test a per-project Lima
  (`vz` + `virtiofs` + Rosetta 2) VM with its own private `dockerd` using a
  standalone YAML and manual commands.
- **Validate the host-side network boundary in the spike.** Giving Pi access to
  a VM's `dockerd` grants effective root inside that VM (for example
  `docker run --privileged --net=host`), which can bypass guest-side
  `iptables`. Any micro-VM backend that exposes `dockerd` must prove host-side
  network isolation outside the guest kernel before we commit to integrating
  it.

## Alternatives considered

### Pi isolation options evaluated

- **Plain Docker (Pi docs):** Rejected as a replacement. Pithos is already a
  more mature version of this model (non-root user, per-project volume, same
  host path for `.NET` build outputs, `host_guard`, host search broker,
  declarative toolchains). Only minor takeaway: evaluate `--ignore-scripts` for
  Pi's `npm install`.
- **Docker Sandboxes (`sbx`):** Rejected as a replacement today. Its security
  architecture is strong—one micro-VM per sandbox, private Docker Engine inside
  the VM, macOS Keychain credential injection via a host proxy, deny-by-default
  network policy, same-path mounts, and `--clone` mode—and it does not require
  Docker Desktop. However, it requires a Docker account login and sends CLI and
  MCP usage telemetry by default (local usage analytics can be disabled with
  `telemetry.disabled`); Pi support (`docker.io/sbx/pi`) is thin and awkward
  with Pi's interactive OAuth subscriptions (`openai-codex`, Google AI Ultra);
  `--clone` rejects linked Git worktrees; and switching would lose Pithos's
  declarative toolchains, Guild runtime patching, clipboard bridge, and
  `--browser=host`.
  *Revisit if:* `sbx` drops mandatory account sign-in or supports Pi OAuth
  cleanly and we want to evaluate it as an optional backend.
- **NVIDIA OpenShell:** Rejected for daily local development. Its kernel-level
  enforcement (Landlock, seccomp user-notification, external supervisor with
  per-binary and per-endpoint credential rules, policy prover) is strong, but
  its gateway/supervisor/profile control plane and upload/download workspace
  model add too much ceremony for interactive local coding next to an IDE.
  *Revisit if:* we later need headless remote or CI Pi workers on untrusted
  repositories.
- **Gondolin (Earendil):** Rejected today. Used as a Pi extension (host Pi
  routing built-in tools into a `libkrun` micro-VM), all other extensions
  (`pithos-kit`, `guild`, `web`, `clio`, `plan`, `pithos-commit`) still run
  unisolated on the host and host env vars leak into VM commands unless
  scrubbed. Even as a full Docker replacement—where `gondolin build` can now
  export an OCI image such as `debian:bookworm-slim` as a rootfs base via
  Docker/Podman—its network mediation still does not support HTTP/2 or HTTP/3,
  and `libkrun`'s virtio-fs serves one request at a time over a socket (slower
  than QEMU vhost-user on large reads and writes).
  *Revisit if:* Gondolin adds HTTP/2/HTTP/3 and faster Apple Silicon `libkrun`
  virtio-fs (plus whole-Pi isolation without a separate OCI/ext4 build
  pipeline)—Earendil builds both Pi and Gondolin, so it stays on the
  watchlist.

### Micro-VM backends evaluated for nested Docker / Testcontainers

Running `dockerd` inside a Linux VM on Apple Silicon (`Virtualization.framework`)
or Linux KVM needs only normal Linux namespaces, cgroups v2, overlayfs, and
netfilter—not nested hardware virtualization.

- **Lima (`limactl`, CNCF Incubating, Apache-2.0) — Selected for spike:**
  Native `vz` + `virtiofs` + Rosetta 2 (for `amd64`-only Testcontainers images
  such as SQL Server) on macOS, KVM on Linux, zero vendor login or telemetry,
  and lets Pithos reuse its existing `.pithos` Docker build/run pipeline by
  targeting a per-project VM's Docker socket. Since Lima 2.3 (`vz` only),
  `networkOpts.hostLoopback: false` provides a built-in opt-in that blocks
  guest access to host loopback (`host.lima.internal` / `192.168.5.2`), but it
  does not block host services listening on all interfaces via the Mac's LAN
  IP or other LAN hosts—and it cuts off Pithos's loopback-only macOS bridges
  (web search, clipboard, host browser).
- **Docker Sandboxes (`sbx`) as an optional backend:** Rejected for now for the
  same login, default-on telemetry, closed-daemon, and Pi OAuth reasons above,
  even though it already bundles host-side network enforcement.
- **Apple `container` (`apple/container`, Swift, Apache-2.0):** Rejected for
  now. Fast native Apple Silicon micro-VMs, but macOS-only (no Linux support),
  young 1.x ecosystem, and nested `dockerd` runs on a lightweight Kata VM
  kernel not specifically built for Docker Engine (for example,
  `CONFIG_NF_TABLES` was missing in `0.7.1` before being enabled in `0.9.0`,
  [apple/container#1002](https://github.com/apple/container/issues/1002)).
- **Custom `libkrun` / `vfkit` VMM in Rust (or Gondolin):** Rejected.
  Maintaining an embedded VMM, guest kernel with `dockerd` modules, virtio-fs
  layer, and userspace network stack inside Pithos would quickly erase the
  simplification achieved in ADR 0005.

## Main trade-offs

- Staying on Pithos means we carry the work of closing its credential, egress,
  and `--clone` gaps ourselves, one small increment at a time, instead of
  inheriting `sbx`'s turnkey proxy and micro-VM isolation today.
- Spiking Lima avoids vendor lock-in and preserves Pithos's Docker toolchain
  pipeline, but network isolation on Lima is partial out of the box:
  `networkOpts.hostLoopback: false` (Lima >= 2.3, `vz` only) blocks only host
  loopback, leaving host services bound to all interfaces (via the Mac's LAN
  IP) and other LAN hosts reachable, while breaking Pithos's loopback-only
  macOS bridges (web search, clipboard, host browser) until an alternative
  transport is solved. Per-project VMs also duplicate Docker image caches
  unless paired with a shared cache later. If the spike shows host-side
  network isolation and bridge plumbing on Lima are too brittle or complex, we
  stop before writing any Rust backend code (Increment 6) and revisit the
  alternatives.

## Spike findings (2026-12-17)

Ran the manual Lima spike on macOS 27.2.1 (Apple Silicon, Lima 2.3.1,
`vmType: vz`, `mountType: virtiofs`, Rosetta enabled, `--mount-only` on a
disposable project clone, catch-all `portForwards` ignore except
`/var/run/docker.sock`):

- **Nested Docker and Testcontainers — Pass:** Cold VM boot took 66 s (recreate
  under 1 min); `$HOME` and `~/.config/pithos` were absent inside the VM;
  Rosetta ran `linux/amd64` (`x86_64`). A full `.NET 10` integration suite
  (`Testcontainers.PostgreSql` 4.16, `postgres:18.6`) ran inside the VM with
  **1,523 / 1,523 passing** (3 m 20 s test time, zero Testcontainers config
  changes), and host Docker Desktop saw none of the spike containers.
  *(Not measured: post-run VM disk usage and Testcontainers under Run 2's
  `hostLoopback: false`.)*
- **Host-side network boundary — Partial:** Probed from
  `docker run --rm --privileged --net=host` inside the VM against two host
  listeners (`127.0.0.1:18999` and `0.0.0.0:18998`), the LAN router, and
  `169.254.169.254`:
  - **Run 1 (Lima defaults):** Mac loopback (`host.lima.internal`,
    `192.168.5.2`, `host.docker.internal`), Mac LAN IP (`0.0.0.0` listener),
    and the LAN router were all reachable (`200`); `169.254.169.254` was
    blocked.
  - **Run 2 (`networkOpts.hostLoopback: false`):** All Mac loopback paths and
    `169.254.169.254` were blocked (connection refused) from outside the guest
    kernel, while outbound internet still worked—but the Mac LAN IP (`0.0.0.0`
    listener) and the LAN router remained reachable (`200`).
- **Pithos as-is against the Lima socket — Fails on host mounts:**
  `pithos run -- echo ok` pulled/built the base and project images inside the
  VM's `dockerd` (~28 s), then failed because Pithos bind-mounts host files
  outside the project (`~/.pithos-run-files/run-*/extensions.list`, plus
  `~/.pi/agent/AGENTS.md` and `xclip` shims). `host_guard` /
  `host.docker.internal` behavior was not observed before that mount error (no
  `host_guard` output appeared; whether the guard ran is unknown).

Increment 6 remains gated until two design gaps are solved: (1) a host-side
control for the Mac LAN IP / LAN devices beyond `hostLoopback: false`—candidate
paths include a one-time macOS `pf` anchor installed as root at setup time
(leaving later Pithos launches unprivileged; trade-offs: one-time root step,
macOS-only, anchor lifecycle) or a host-side userspace network/proxy—and (2) a
transport for Pithos's per-run host bridges (web search, clipboard, host
browser) and per-run config files that works without reopening host loopback.
