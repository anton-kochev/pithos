# ADR 0009: Host-held LLM provider credentials via a per-run HTTPS broker

- Date: 2026-12-19
- Status: Accepted

## Context

In Pithos, Pi's OAuth provider credentials (`openai`, `openai-codex`,
`google-ai-ultra`) have lived in `~/.pi/agent/auth.json` inside each project's
persistent volume (`pithos-home-<project>`). Any prompt-injected command running
inside the container can read that file and exfiltrate the access tokens,
rotating refresh tokens, and Google's DPoP private key (`dpopKey`). Parallel
`--clone` runs on the same project also share that volume and can race when Pi
rotates OAuth refresh tokens.

Increment 4a (`src/github_broker/`) established a per-run host `CONNECT` proxy
on macOS using a `NameConstraints`-scoped ephemeral CA, a 32-byte per-run proxy
token passed only through Docker's client environment, and startup cleanup of
old in-container tokens.

Inspecting Pi 1.10.0 (`@earendil-works/pi-coding-agent` and
`@earendil-works/pi-ai`) surfaced four protocol facts that shaped the design:

1. **Google AI Ultra DPoP is refresh-only:** Model calls
   (`POST https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota`)
   use a plain `Authorization: Bearer <access>` header. RFC 9449 ES256 DPoP
   proofs are required only on `POST https://oauth2.googleapis.com/token` during
   sign-in and token refresh.
2. **Pi's HTTP client honors `HTTPS_PROXY` and `NODE_EXTRA_CA_CERTS`:** Pi's
   `configureHttpDispatcher()` installs `undici.EnvHttpProxyAgent({ allowH2: false, proxyTunnel: true })`
   and `undici.install()`. Both Node 24 (Guild runtime) and Bun 1.4.5 honor
   `HTTPS_PROXY` with Basic auth and `NODE_EXTRA_CA_CERTS` with a
   `NameConstraints` CA over HTTP/1.1.
3. **Container placeholder invariants:** `openai-responses.js` detects ChatGPT
   Sign-In by checking `baseUrl === "https://api.openai.com/v1"` and
   `!apiKey.startsWith("sk-")`, so `baseUrl` cannot be rewritten and the
   placeholder `access` token must not start with `sk-`.
   `openai-codex-responses.js` parses `access` as a 3-part JWT with `atob()` to
   extract `chatgpt_account_id` before sending any request, so its placeholder
   must be a synthetic 3-part JWT with standard base64 payload and the host must
   replace both `Authorization` and `chatgpt-account-id`.
4. **Pi's `bash` tool inherits `process.env`:** Setting `HTTPS_PROXY` for Pi
   also exposes it to `bash` tool commands (`npm`, `dotnet`, `cargo`, `pip`,
   `curl`) and Pi's `pi.dev` model-catalog refresh.

*(Note: ADR 0008 is reserved for the Lima micro-VM backend in
[ADR 0007](0007-isolation-strategy-and-alternatives.md).)*

## Decision

- **Sibling LLM broker sharing extracted proxy primitives:** Extract HTTP/1.1
  framing, parameterized `NameConstraints` CA generation, and `CONNECT`/tunnel
  helpers from `src/github_broker/` into `src/https_broker/`, and add
  `src/llm_broker/` on its own port with its own CA. Keeping separate CAs and
  ports preserves least privilege (`git`/`gh` never trust the LLM CA; Node/Bun
  never trusts the GitHub CA) and keeps 4a's GitHub broker limits unchanged.
- **Provider scope (`openai`, `openai-codex`, `google-ai-ultra`):** Store real
  OAuth credentials on the host in `~/.config/pithos/llm/auth.json` (`0700` dir,
  `0600` regular file, `nlink == 1`, outside all bind mounts, listed in
  `CONTROL_DIRS`). Intercept only the configured providers' exact inference
  endpoints (`POST /v1/responses`, `POST /backend-api/codex/responses`,
  `POST /v1beta/interactions:createPerUserQuota`) and stream SSE responses
  chunk-by-chunk. Two read-only usage endpoints (`GET /backend-api/wham/usage`,
  `GET /v1alpha:getUsagePerUserQuota`) are also forwarded so quota meters keep
  working (added 2026-12-22). They change nothing upstream, but code in the
  container can read whatever account details those responses contain.
- **Host-side refresh behind `flock`:** Place synthetic placeholder entries with
  year-2100 expiry (`4102444800000`) and no `dpopKey` or `client` in the
  container so Pi never attempts a refresh. Refresh expiring tokens on the host
  behind an exclusive `flock` (`auth.lock`) with double-checked locking (using
  `ring` ES256 raw `R||S` signing for Google AI Ultra DPoP). For Google AI
  Ultra, `pithos auth import` extracts Pi's public Desktop OAuth client ID and
  secret from `client-identity.js` via a locked-down `--network none --read-only`
  helper—trying the current project image (`pithos:<project>`, which installs
  the pinned Pi version the user logged in with) first and falling back to
  `BASE_IMAGE_REF`, printing only the image ref used—and stores them under the
  host `google-ai-ultra` entry (`client: { id, secret }`), keeping them out of
  Pithos's repository and out of containers. Trust note: Google's token
  endpoint (`https://oauth2.googleapis.com/token`) is hardcoded in the host
  broker, so a fake client planted in a project image can only make refresh
  fail—it cannot redirect the refresh token or DPoP proof (meanwhile, reading
  the project volume's `auth.json` for `--from-project` still uses only
  `BASE_IMAGE_REF`). Return provider-named `401` JSON errors on refresh failure
  instructing the user to re-login and import (or re-run `pithos auth import`
  when Google client config is missing), never echoing token values or client
  secrets.
- **Blind-tunnel other `:443` traffic to public IPs under a separate cap:** Set
  `HTTPS_PROXY`, `NO_PROXY`, and `NODE_EXTRA_CA_CERTS` in `scripts/pi-launch`
  (leaving `HTTP_PROXY` unset). Blind-tunnel non-LLM `:443` hosts (including
  `pi.dev`, package registries, and OAuth token hosts for `/login`) only after
  verifying every resolved IP is globally routable (blocking loopback, RFC 1918,
  link-local/`169.254/16`, CGNAT, ULA, and IPv4-mapped non-public addresses to
  preserve `host_guard`). Enforce separate connection caps: `32` for intercepted
  LLM calls and `256` for blind tunnels so package installs cannot starve LLM
  traffic.
- **Codex WebSocket fallback via `426`:** Answer `GET /backend-api/codex/responses`
  with `Upgrade: websocket` locally with `426 Upgrade Required` so Pi falls back
  immediately to zstd-compressed SSE (`POST /backend-api/codex/responses`).
- **Import-based host management (no native `pithos auth login`):** Ship
  `pithos auth import [path | --from-project] [--provider <name>] [--yes]`,
  `pithos auth status`, and `pithos auth logout <provider>`. Re-login uses
  `/login` inside Pi followed by `pithos auth import --from-project`; the next
  container start removes only the brokered providers' volume entries and merges
  fresh placeholders in `entrypoint.sh` Job 4. To mitigate an untrusted
  container overwriting `auth.json` with an attacker's tokens before import,
  `pithos auth import` always runs its volume helper in the trusted base image
  (never the project image), defaults to new/changed entries (or `--provider`),
  displays non-secret account identities from token claims (email / `accountId`,
  or public DPoP key thumbprint for Google AI Ultra), and requires explicit
  confirmation unless `--yes` is passed.
- **macOS only for now; unconfigured behavior unchanged:** Gate on
  `cfg!(target_os = "macos")` like 4a. Without `~/.config/pithos/llm/auth.json`,
  Pithos runs exactly as before.

## Alternatives considered

- **Merge GitHub and LLM into one proxy/CA:** Rejected because one CA would span
  both GitHub and LLM domains and couple static `.env` GitHub tokens with
  mutable, locked OAuth refresh state.
- **Refuse all non-LLM hosts and monkey-patch Node/Bun to proxy only LLM hosts:**
  Rejected because maintaining both Node (`undici`) and Bun (`fetch`/`WebSocket`)
  preload hooks is fragile across Pi upgrades, whereas public-IP-filtered blind
  tunneling works across runtimes with zero Pi patches.
- **Proxy Codex WebSocket upgrades bidirectionally:** Deferred to keep v1 small
  (~180 extra lines for a non-blocking TLS relay loop); `426` triggers Pi's
  built-in SSE fallback cleanly.
- **Native Rust `pithos auth login <provider>`:** Deferred (~380 extra lines of
  PKCE/callback/ID-token flows duplicating Pi's login code); `/login` inside Pi
  plus `pithos auth import --from-project` works without requiring a host Pi
  installation.
- **Replace the entire volume `auth.json` unconditionally on startup:** Rejected
  because stripping only brokered providers preserves any unbrokered provider
  credentials the user keeps in the volume.

## Main trade-offs

- **Live-run abuse window:** While a container is running, code inside it can
  still send inference requests through the per-run proxy using the user's
  subscriptions—it just cannot steal the underlying access tokens, refresh
  tokens, or DPoP key (same trade-off as the GitHub broker).
- **Brief volume exposure during `/login`:** Re-logging in via `/login` inside
  Pi writes real tokens into the project volume until the next `pithos` start
  retires them. Users must run `pithos auth import --from-project` and restart
  promptly after `/login`.
- **Coupling to Pi's OAuth refresh contracts:** The host broker mirrors Pi's
  OAuth client IDs and refresh endpoints (`openai`, `openai-codex`,
  `google-ai-ultra`), so a future Pi upgrade that changes those contracts can
  break host-side refresh until Pithos is updated.
- **Proxy URL userinfo and non-443 HTTPS in `bash` tools:** Because Pi's
  `bash` tool inherits `HTTPS_PROXY` containing `pithos:<token>@...` and the
  broker only tunnels port `443`, HTTPS requests to non-443 ports get `403`,
  and any CLI tool that rejects userinfo in `HTTPS_PROXY` must be run with
  `env -u HTTPS_PROXY -u https_proxy`.
