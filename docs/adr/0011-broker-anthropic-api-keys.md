# ADR 0011: Broker Anthropic API keys on the host

- Date: 2026-12-22
- Status: Accepted
- Extends: [ADR 0009](0009-host-llm-credential-broker.md)

## Context

ADR 0009 limits the LLM broker to three OAuth providers. An Anthropic API key
therefore has to be entered with `/login` in every project, and stays readable
by any code in that project's container. `pithos auth import` skips it, so
logging in to Pi on the Mac has no effect in Pithos.

Pi 1.10.0 calls `POST /v1/messages?beta=true` and sends the key in `x-api-key`.
Anthropic also accepts API keys as `Authorization: Bearer`, and asks clients to
send only one of the two headers.

## Decision

Add `anthropic` to the brokered providers, for API keys only.

- The key lives in `~/.config/pithos/llm/auth.json` in Pi's own form
  (`{"type":"api_key","key":"..."}`). Containers get a placeholder key.
- Only `POST /v1/messages`, with or without `?beta=true`, receives the key. The
  broker drops `x-api-key` and sends the real key as a Bearer header.
- Keys are never refreshed. After a `401`, the broker re-reads the host file and
  otherwise lets Anthropic's error reach Pi.
- As with the other providers, one host credential serves every project.

## Alternatives considered

- **Keep using `/login` per project:** no code, but the real key stays readable
  in every container that uses it.
- **Broker Claude Pro/Max OAuth too:** needs another refresh flow. Not needed for
  API keys, so left out.
- **Allow the whole Anthropic API:** Pi needs only Messages. Files, batches and
  other endpoints would give code in the container more reach with the same key.

## Main trade-offs

- The host key overrides everything else sent to `api.anthropic.com` from a
  container, including an app's own key.
- A Claude Pro/Max login in a project volume is replaced by the placeholder, so
  that project moves from the subscription to paid API usage.
- While a run is live, code in the container can still spend money on the key
  through the proxy. It cannot read the key.
