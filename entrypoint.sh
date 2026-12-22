#!/usr/bin/env bash
# entrypoint.sh — runs as PID 2 on every container start, under tini.
#
# Jobs (in order):
#   1. Seed pi-config defaults from /opt/pi-defaults/ into ~/.pi/agent/
#      (no-clobber except the image-owned pithos-instructions.ts extension)
#   2. Set git identity from GIT_USER_NAME / GIT_USER_EMAIL env vars
#   3. With the host GitHub broker ready, delete old in-container tokens
#   4. With the host LLM broker ready, retire brokered provider tokens in
#      ~/.pi/agent/auth.json (and legacy oauth.json) and install placeholders
#   5. exec the command passed to docker run (default: `sleep infinity`)
#
# Pi version is determined at image build time: from `pi.version` in
# `.pithos` if set, otherwise the base image's floor. The entrypoint no
# longer reinstalls pi at startup — that silently clobbered user state.
#
# GitHub: with ~/.config/pithos/github/.env on the host, git and gh go through
# the host's per-run GitHub broker and no token lives in the container.
# Without it, `bootstrap.sh` still runs `gh auth login` into the project volume.
#
# This script is idempotent: safe to run on every container start.

set -euo pipefail

PI_AGENT_DIR="/home/pi/.pi/agent"
DEFAULTS_DIR="/opt/pi-defaults"

# Run Pi's package-management commands with the base image's Node/npm, not a
# project-selected Node under /opt/node. This keeps extension reconciliation
# independent from the project's runtime compatibility requirements. A
# subshell prevents the infrastructure-only PATH from leaking to user code.
pi_manage() (
  export PATH="/usr/bin:/bin:/opt/cargo/bin:/opt/go/bin:/usr/local/go/bin:/usr/local/bin:/usr/sbin:/sbin"
  exec /usr/bin/node /opt/pi-npm/bin/pi "$@"
)

# Refuse redirected directories before seeding or refreshing managed files.
# A file symlink is safe: the atomic rename below replaces the link itself.
if [[ -L "$PI_AGENT_DIR" || -L "$PI_AGENT_DIR/extensions" ]]; then
  echo "pithos: cannot refresh pithos-instructions.ts through a symlinked agent/extensions directory" >&2
  exit 1
fi

# Ensure the directory structure exists.
mkdir -p "$PI_AGENT_DIR/sessions"

# Stage beside the destination so rename publishes a complete file atomically.
write_settings_atomically() (
  local target="$1"
  local dir base staged
  dir=$(dirname -- "$target")
  base=$(basename -- "$target")
  staged=$(mktemp "$dir/.${base}.XXXXXX") || return 1
  trap 'rm -f -- "$staged"' EXIT
  cat > "$staged" || return 1
  if [[ -f "$target" && ! -L "$target" ]]; then
    chmod --reference="$target" "$staged" || return 1
  else
    chmod 0644 "$staged" || return 1
  fi
  mv -fT -- "$staged" "$target"
)

write_auth_atomically() (
  local target="$1"
  local dir base staged
  dir=$(dirname -- "$target")
  base=$(basename -- "$target")
  staged=$(mktemp "$dir/.${base}.XXXXXX") || return 1
  trap 'rm -f -- "$staged"' EXIT
  chmod 0600 "$staged" || return 1
  cat > "$staged" || return 1
  mv -fT -- "$staged" "$target"
)

# Serialize shared-volume startup mutations (seeding, settings.json updates,
# and extension reconciliation) across concurrent runs of the same project.
# Running inside a subshell ensures fd 9 closes and releases the lock before
# `exec "$@"` starts the long-lived Pi process.
LOCK_FILE="$PI_AGENT_DIR/.pithos-entrypoint.lock"
if [[ -L "$LOCK_FILE" ]]; then
  echo "pithos: refusing symlinked startup lock $LOCK_FILE" >&2
  exit 1
fi
(
  if ! flock -n 9; then
    echo "pithos: waiting for another pithos startup on this project..." >&2
    flock -x 9
  fi

  # ─── Job 1: seed pi-config defaults ──────────────────────────────────
  # cp -rn = recursive, no-clobber. Existing files (including bind-mounted
  # ones from the pithos launcher) are left alone. Only fresh volumes get
  # their defaults populated from the image-baked /opt/pi-defaults/.
  if [[ -d "$DEFAULTS_DIR" ]]; then
    cp -rn "$DEFAULTS_DIR"/. "$PI_AGENT_DIR"/ 2>/dev/null || true
  fi

  # This one extension is image-owned, unlike user extensions and config.
  # Stage beside the destination so rename publishes a complete file atomically.
  refresh_instructions() (
    local extensions="$PI_AGENT_DIR/extensions"
    local staged
    mkdir -p "$extensions" || return 1
    staged=$(mktemp "$extensions/.pithos-instructions.XXXXXX") || return 1
    trap 'rm -f -- "$staged"' EXIT
    cp "$DEFAULTS_DIR/extensions/pithos-instructions.ts" "$staged" || return 1
    chmod 0644 "$staged" || return 1
    mv -fT -- "$staged" "$extensions/pithos-instructions.ts"
  )
  if ! refresh_instructions; then
    echo "pithos: failed to refresh managed pithos-instructions.ts" >&2
    exit 1
  fi

  # ─── Job 1a: seed Pi preferences on file creation ────────────────────
  # Pi owns the preferences after creation. An absent key can be a user choice.
  settings="$PI_AGENT_DIR/settings.json"
  if [[ ! -e "$settings" && ! -L "$settings" ]]; then
    write_settings_atomically "$settings" <<'JSON'
{
  "retry": {
    "enabled": true,
    "maxRetries": 1,
    "baseDelayMs": 2000,
    "provider": { "maxRetries": 0, "maxRetryDelayMs": 60000 }
  },
  "defaultProvider": "openai-codex",
  "defaultThinkingLevel": "high",
  "theme": "auric-light/auric-dark",
  "transport": "auto",
  "steeringMode": "all",
  "followUpMode": "one-at-a-time",
  "treeFilterMode": "all",
  "tuiMode": "regular",
  "doubleEscapeAction": "tree",
  "editorPaddingX": 0,
  "enableSkillCommands": true,
  "autocompleteMaxVisible": 5,
  "markdown": { "mermaid": "streaming" },
  "images": { "autoResize": true, "blockImages": false },
  "terminal": { "showTerminalProgress": true, "clearOnShrink": false },
  "modelThinkingLevels": {
    "openai-codex/gpt-5.6-sol": "high",
    "openai-codex/gpt-5.6-terra": "high",
    "openai-codex/gpt-5.6-luna": "high",
    "openai-codex/gpt-6-astra": "medium",
    "openai-codex/gpt-5.4-mini": "medium"
  }
}
JSON
  elif merged=$(jq -Rs '
      # Leave timeouts to Pi. Provider-internal retries can hide a stall from Pi,
      # so keep the explicit retry safeguard for existing homes.
      fromjson as $saved
      | {retry: {provider: {maxRetries: 0}}} * $saved
      | select(. != $saved)
    ' "$settings" 2>/dev/null); then
    if [[ -n "$merged" ]]; then
      printf '%s\n' "$merged" | write_settings_atomically "$settings"
    fi
  else
    echo "pithos: warning: cannot read ${settings} as a JSON object; leaving Pi settings unchanged" >&2
  fi

  # ─── Job 1b: reconcile pi.extensions from /etc/pithos/extensions.list ─
  # Pithos mounts this manifest read-only when `.pithos` declares
  # `pi.extensions`. Each line is `<name>\t<spec>` where `<spec>` is
  # `npm:<version>` or `git:<url>#<ref>`. Per-line failures are warned and
  # skipped so one bad spec doesn't break startup.
  #
  # npm: drift-aware. Reads the pinned version from ~/.pi/agent/settings.json
  # (via jq, baked into the base image). Matching version → no-op. Different
  # pinned version → `pi remove` then `pi install`. pi's own install command
  # strips the version from its match key, so without the explicit remove it
  # would silently leave the old pinned entry intact while updating the npm
  # cache — Pi would keep loading the old version on startup.
  #
  # git: still additive-only via the extensions-dir existence check (no drift
  # detection yet — same bug class on pi's side, but no concrete report).
  MANIFEST="/etc/pithos/extensions.list"
  EXT_ROOT="$PI_AGENT_DIR/extensions"
  if [[ -r "$MANIFEST" ]]; then
    mkdir -p "$EXT_ROOT"
    while IFS=$'\t' read -r ext_name ext_spec; do
      [[ -z "$ext_name" ]] && continue
      case "$ext_spec" in
        npm:*)
          ext_version="${ext_spec#npm:}"
          settings="$PI_AGENT_DIR/settings.json"
          pinned=""
          if [[ -r "$settings" ]]; then
            pinned=$(jq -r --arg name "$ext_name" '
              .packages // []
              | map(if type == "string" then . else .source end)
              | map(select(startswith("npm:" + $name + "@")))
              | (.[0] // "")
              | ltrimstr("npm:" + $name + "@")
            ' "$settings" 2>/dev/null || echo "")
          fi
          if [[ "$pinned" == "$ext_version" ]]; then
            continue
          fi
          if [[ -n "$pinned" ]]; then
            if ! pi_manage remove "npm:${ext_name}" >&2; then
              echo "pithos: warning: failed to remove stale ${ext_name}@${pinned} before upgrade" >&2
            fi
          fi
          if ! pi_manage install "npm:${ext_name}@${ext_version}" >&2; then
            echo "pithos: warning: failed to install npm extension ${ext_name}@${ext_version}" >&2
          fi
          ;;
        git:*)
          if [[ -e "$EXT_ROOT/$ext_name" ]]; then
            continue
          fi
          rest="${ext_spec#git:}"
          ext_url="${rest%#*}"
          ext_ref="${rest##*#}"
          pi_err=$(pi_manage install "git:${ext_url}@${ext_ref}" 2>&1 >&2) || {
            echo "pithos: warning: failed to install git extension ${ext_name} from ${ext_url}@${ext_ref}" >&2
            [[ -n "$pi_err" ]] && echo "pithos:   pi stderr: ${pi_err}" >&2
          }
          ;;
        *)
          echo "pithos: warning: ignoring extension ${ext_name} with unknown spec ${ext_spec}" >&2
          ;;
      esac
    done < "$MANIFEST"

    # ─── Job 1c: prune npm extensions absent from the manifest ──────────
    # The reconcile loop above installs and upgrades but never removes.
    # Without this pass, an npm extension dropped from .pithos lingers in
    # ~/.pi/agent/settings.json forever (the project volume persists it)
    # and keeps exporting commands on every startup — visible to the user
    # as duplicated `/cmd:1, /cmd:2` entries.
    #
    # npm only. Git extensions stay additive-only (see the `git:` case in the
    # reconcile loop above). Every npm package must be declared in `.pithos`;
    # there are no image-baked packages exempt from pruning.
    settings="$PI_AGENT_DIR/settings.json"
    if [[ -r "$settings" ]]; then
      manifest_npm_names=$(awk -F'\t' '$2 ~ /^npm:/ { print $1 }' "$MANIFEST")
      while IFS= read -r installed; do
        [[ -z "$installed" ]] && continue
        if ! printf '%s\n' "$manifest_npm_names" | grep -Fxq -- "$installed"; then
          if ! pi_manage remove "npm:${installed}" >&2; then
            echo "pithos: warning: failed to prune stale ${installed}" >&2
          fi
        fi
      # The version strip uses a lookbehind so it only eats a *trailing* version,
      # never a leading npm scope: `@scope/pkg` has no version and must survive
      # whole. Without it, `sub("@[^@]*$"; "")` matches from index 0 and returns
      # "" for every unversioned scoped package, which the empty guard above
      # would then skip.
      done < <(jq -r '
        .packages // []
        | map(if type == "string" then . else .source end)
        | map(select(startswith("npm:")))
        | map(sub("^npm:"; "") | sub("(?<=.)@[^@]*$"; ""))
        | .[]
      ' "$settings" 2>/dev/null)
    fi
  fi

  # ─── Job 4: retire brokered LLM tokens and install placeholders ─────
  # Serialized under the startup lock because parallel runs share
  # pithos-home-<project>. Only brokered providers are retired and replaced;
  # any unbrokered provider entries stay intact.
  LLM_DUMMY_AUTH="/run/pithos-llm/auth.json"
  if [[ "${PITHOS_LLM_STATUS:-}" == "ready" && -r "$LLM_DUMMY_AUTH" ]]; then
    auth_file="$PI_AGENT_DIR/auth.json"
    oauth_file="$PI_AGENT_DIR/oauth.json"
    retired_llm=()

    existing_auth="{}"
    if [[ -f "$auth_file" && ! -L "$auth_file" ]]; then
      if parsed_auth=$(jq -ce 'if type == "object" then . else error("not object") end' "$auth_file" 2>/dev/null); then
        existing_auth="$parsed_auth"
      fi
    fi

    while IFS= read -r provider; do
      [[ -n "$provider" ]] && retired_llm+=("$provider")
    done < <(jq -rn --argjson existing "$existing_auth" --slurpfile dummy "$LLM_DUMMY_AUTH" '
      ($dummy[0] // {}) as $d
      | ($d | keys[]) as $k
      | select(($existing | has($k)) and ($existing[$k] != $d[$k]) and (($existing[$k].refresh // "") != "pithos-broker"))
      | $k
    ' 2>/dev/null)

    merged_auth=$(jq -n --argjson existing "$existing_auth" --slurpfile dummy "$LLM_DUMMY_AUTH" '
      $existing + ($dummy[0] // {})
    ' 2>/dev/null)
    if [[ -n "$merged_auth" ]]; then
      if [[ ! -f "$auth_file" || -L "$auth_file" ]] || ! jq -ne --argjson a "$existing_auth" --argjson b "$merged_auth" '$a == $b' >/dev/null 2>&1; then
        printf '%s\n' "$merged_auth" | write_auth_atomically "$auth_file"
      fi
    fi

    if [[ -f "$oauth_file" && ! -L "$oauth_file" ]]; then
      if existing_oauth=$(jq -ce 'if type == "object" then . else error("not object") end' "$oauth_file" 2>/dev/null); then
        while IFS= read -r provider; do
          [[ -n "$provider" ]] && retired_llm+=("$provider")
        done < <(jq -rn --argjson existing "$existing_oauth" --slurpfile dummy "$LLM_DUMMY_AUTH" '
          (($dummy[0] // {}) | keys[]) as $k
          | select($existing | has($k))
          | $k
        ' 2>/dev/null)
        stripped_oauth=$(jq -n --argjson existing "$existing_oauth" --slurpfile dummy "$LLM_DUMMY_AUTH" '
          reduce (($dummy[0] // {}) | keys[]) as $k ($existing; del(.[$k]))
        ' 2>/dev/null)
        if [[ "$stripped_oauth" == "{}" ]]; then
          rm -f -- "$oauth_file"
        elif [[ -n "$stripped_oauth" && "$stripped_oauth" != "$existing_oauth" ]]; then
          printf '%s\n' "$stripped_oauth" | write_auth_atomically "$oauth_file"
        fi
      fi
    elif [[ -L "$oauth_file" ]]; then
      rm -f -- "$oauth_file"
    fi

    if (( ${#retired_llm[@]} > 0 )); then
      unique_retired=$(printf '%s\n' "${retired_llm[@]}" | sort -u | awk 'NR>1{printf ", "} {printf "%s", $0}')
      echo "pithos: removed old LLM tokens from this project's volume (${unique_retired}). Revoke them on the provider if exposed: deleting the file does not." >&2
    fi
  elif [[ -f "$PI_AGENT_DIR/auth.json" && ! -L "$PI_AGENT_DIR/auth.json" ]]; then
    stale_placeholders=$(jq -r '
      if type == "object" then
        [to_entries[] | select((.value | type == "object") and ((.value.refresh // "") == "pithos-broker" or ((.value.key // "") | tostring | startswith("pithos-broker")))) | .key]
        | sort | join(", ")
      else "" end
    ' "$PI_AGENT_DIR/auth.json" 2>/dev/null || echo "")
    if [[ -n "$stale_placeholders" ]]; then
      echo "pithos: warning: ~/.pi/agent/auth.json still holds Pithos broker placeholders (${stale_placeholders}) while host LLM credentials are off. Run /login inside Pi, or restore host credentials with \`pithos auth import\`." >&2
    fi
  fi
) 9>"$LOCK_FILE"

# ─── Job 2: set git identity from env vars ───────────────────────────
# Only explicitly supplied container environment values are used; Pithos does
# not import workspace .env files.
# If unset, skip silently — allows the image to work without them too.
if [[ -n "${GIT_USER_NAME:-}" && -n "${GIT_USER_EMAIL:-}" ]]; then
  git config --global user.name  "$GIT_USER_NAME"
  git config --global user.email "$GIT_USER_EMAIL"
  git config --global init.defaultBranch main
  git config --global pull.rebase false
fi

# ─── Job 3: retire in-container GitHub tokens ────────────────────────
# With the host GitHub broker ready, git and gh never need a token in here.
# Remove the ones an earlier `gh auth login` left in this project's volume.
if [[ "${PITHOS_GITHUB_STATUS:-}" == "ready" ]]; then
  retired=()
  for token_file in /home/pi/.config/gh/hosts.yml /home/pi/.git-credentials; do
    if [[ -e "$token_file" || -L "$token_file" ]] && rm -f -- "$token_file"; then
      retired+=("$token_file")
    fi
  done
  if (( ${#retired[@]} > 0 )); then
    echo "pithos: removed old GitHub tokens from this project's volume (${retired[*]}). Revoke them on GitHub: deleting the file does not." >&2
  fi
fi

# ─── Hand off to the command the container was launched with ────────
# `exec` replaces this shell with the new process — no extra fork,
# no extra layer in the process tree. pi becomes PID 2 under tini.
exec "$@"
