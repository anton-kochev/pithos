# Common Pithos issues

Look up the exact error text here, then follow the fix. Pi sees this file at
`/opt/pi-defaults/common-issues.md` inside the container.

**If you are Pi:** you run inside the container. The `pithos` and Docker
commands below run on the user's machine, so you can't run them. Diagnose what
you can, then give the user the exact command. `.pithos` changes apply on the
next `pithos` start; it may be read-only for you, so propose the edit if it is.
Never print tokens or keys from `auth.json`.

## Logins

### `401 pithos llm broker: <provider> token refresh failed (… invalid_grant)`

The login stored on the host expired or was revoked. Google AI Ultra logins last
7 days, so this comes back weekly. The order matters:

1. In Pi: run `/login` for that provider and finish it in the browser.
2. On the host, in the project directory:
   `pithos auth import --from-project --provider <provider>`
3. Check that the printed account is yours, then confirm.
4. Restart `pithos` soon. That removes the real token from the project volume.

If Pi can't answer because its own provider is the dead one, switch to another
provider with `/model`, or follow these steps by hand.

### `auth import: no new or changed supported logins found`

Also: `<provider>: no real login found in source`. The project volume has only
Pithos placeholders, so there is nothing to import. Run `/login` in Pi first,
in the same project, then import again.

### `token refresh failed (…); re-run pithos auth import`

The host is missing the Google client config. On the host, run
`pithos auth import --from-project --provider google-ai-ultra`. If that finds no
real login, run `/login` in Pi first.

### `auth.json still holds Pithos broker placeholders`

The host has no stored logins, but the project still has placeholders. Run
`/login` in Pi, or import a login on the host with `pithos auth import`.
`pithos auth status` shows what the host has.

## Startup and images

### `base-image refresh failed; using cached base: docker pull … exceeded 30 seconds`

Harmless: Pithos uses the cached base image. The download didn't finish in 30
seconds. To stop the warning, run this once on the host, with no time limit:
`docker pull ghcr.io/anton-kochev/pithos:base`. The next start may rebuild the
project image.

### `host guard: … base image predates the Pithos host guard`

The base image has no `iptables`. Start `pithos` without `--no-build` to refresh
it. For a locally built base, run `pithos rebuild-base` from the Pithos source.

### `failed to install npm extension <name>@<version>`

Check that the version in `.pithos` under `pi.extensions` exists:
`npm view <name>@<version> version`. If it does, check network access, including
the `egress:` block in `.pithos`, then restart.

## Network

### Can't connect to a service on the host (`host.docker.internal`)

The host guard blocks it by default. Add the port to `.pithos` and restart:

```yaml
host_access:
  ports: [5432]
```

### `pithos egress: blocked <host> (not in egress.allow)`

The project limits outbound traffic. If the user agrees the host is needed, add
it to `egress.allow` in `.pithos` and restart.

### DNS or `fetch` fails, but only with an `egress:` block

Direct connections and DNS are blocked there, so tools must use `HTTPS_PROXY`.
Node's built-in `fetch` ignores it unless `NODE_USE_ENV_PROXY=1` is set.

## GitHub

### `pithos: only these branches can be pushed: …`

The GitHub broker limits pushes; the default is `pithos-clone-*`. Push to an
allowed branch, or ask the user to add one to `github.push_branches` in
`.pithos` and restart. Tags and branch deletion are always refused.

### `github: broker unavailable: GITHUB_TOKEN must be a fine-grained token`

On the host, put a `github_pat_…` token in `~/.config/pithos/github/.env`.
Classic tokens are not accepted.

## Pi stuck on `Working…`

See [TROUBLESHOOTING.md](https://github.com/anton-kochev/pithos/blob/main/TROUBLESHOOTING.md).
