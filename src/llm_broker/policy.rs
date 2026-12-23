//! Pure request policy for intercepted LLM provider API hosts.
//! Only the exact model inference endpoints Pi uses, plus the read-only usage
//! endpoints its quota meter polls, may carry host credentials; everything else
//! on those hosts is refused.

use super::store::ProviderId;
use crate::https_broker::http::{Head, origin_form};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LlmRoute {
    /// Forward to upstream with the provider's real credential headers.
    Forward(ProviderId),
    /// Reject a Codex WebSocket upgrade locally with `426 Upgrade Required` so
    /// Pi immediately falls back to zstd-compressed SSE.
    RejectWebsocket(ProviderId),
}

pub(crate) fn is_websocket_upgrade(head: &Head) -> bool {
    head.header("upgrade")
        .is_some_and(|value| value.trim_ascii().eq_ignore_ascii_case(b"websocket"))
}

pub(crate) fn route(
    provider: ProviderId,
    method: &str,
    target: &str,
    websocket_upgrade: bool,
) -> Result<LlmRoute, String> {
    if !origin_form(target) {
        return Err("malformed request target".into());
    }
    match (provider, method, target) {
        (ProviderId::OpenAi, "POST", "/v1/responses") => Ok(LlmRoute::Forward(ProviderId::OpenAi)),
        (ProviderId::OpenAiCodex, "POST", "/backend-api/codex/responses") => {
            Ok(LlmRoute::Forward(ProviderId::OpenAiCodex))
        }
        (ProviderId::OpenAiCodex, "GET", "/backend-api/codex/responses") if websocket_upgrade => {
            Ok(LlmRoute::RejectWebsocket(ProviderId::OpenAiCodex))
        }
        (ProviderId::GoogleAiUltra, "POST", "/v1beta/interactions:createPerUserQuota") => {
            Ok(LlmRoute::Forward(ProviderId::GoogleAiUltra))
        }
        // Pi's SDK calls the beta form; the plain form is the same endpoint.
        (ProviderId::Anthropic, "POST", "/v1/messages" | "/v1/messages?beta=true") => {
            Ok(LlmRoute::Forward(ProviderId::Anthropic))
        }
        // Read-only quota usage for `@pithos-kit/context-bar`.
        (ProviderId::OpenAiCodex, "GET", "/backend-api/wham/usage")
        | (ProviderId::GoogleAiUltra, "GET", "/v1alpha:getUsagePerUserQuota") => {
            Ok(LlmRoute::Forward(provider))
        }
        _ => {
            let path = target.split_once('?').map_or(target, |(p, _)| p);
            Err(format!(
                "{method} {path} is not allowed on {}",
                provider.api_host()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_model_endpoints_are_allowed_and_codex_ws_is_classified() {
        assert_eq!(
            route(ProviderId::OpenAi, "POST", "/v1/responses", false),
            Ok(LlmRoute::Forward(ProviderId::OpenAi))
        );
        assert_eq!(
            route(
                ProviderId::OpenAiCodex,
                "POST",
                "/backend-api/codex/responses",
                false
            ),
            Ok(LlmRoute::Forward(ProviderId::OpenAiCodex))
        );
        assert_eq!(
            route(
                ProviderId::OpenAiCodex,
                "GET",
                "/backend-api/codex/responses",
                true
            ),
            Ok(LlmRoute::RejectWebsocket(ProviderId::OpenAiCodex))
        );
        assert_eq!(
            route(
                ProviderId::GoogleAiUltra,
                "POST",
                "/v1beta/interactions:createPerUserQuota",
                false
            ),
            Ok(LlmRoute::Forward(ProviderId::GoogleAiUltra))
        );
        for target in ["/v1/messages", "/v1/messages?beta=true"] {
            assert_eq!(
                route(ProviderId::Anthropic, "POST", target, false),
                Ok(LlmRoute::Forward(ProviderId::Anthropic))
            );
        }
    }

    #[test]
    fn usage_endpoints_are_read_only_and_bound_to_their_provider() {
        const CODEX: &str = "/backend-api/wham/usage";
        const GOOGLE: &str = "/v1alpha:getUsagePerUserQuota";
        for (provider, target) in [
            (ProviderId::OpenAiCodex, CODEX),
            (ProviderId::GoogleAiUltra, GOOGLE),
        ] {
            assert_eq!(
                route(provider, "GET", target, false),
                Ok(LlmRoute::Forward(provider))
            );
            for method in ["POST", "PUT", "PATCH", "DELETE", "HEAD"] {
                assert!(route(provider, method, target, false).is_err(), "{method}");
            }
            for suffix in ["?key=x", "/", "/../me"] {
                assert!(route(provider, "GET", &format!("{target}{suffix}"), false).is_err());
            }
        }
        for (provider, target) in [
            (ProviderId::OpenAi, CODEX),
            (ProviderId::OpenAi, GOOGLE),
            (ProviderId::OpenAiCodex, GOOGLE),
            (ProviderId::GoogleAiUltra, CODEX),
        ] {
            assert!(route(provider, "GET", target, false).is_err());
        }
    }

    #[test]
    fn non_inference_paths_methods_and_smuggled_targets_are_denied() {
        for (provider, method, target, ws) in [
            (ProviderId::OpenAi, "GET", "/v1/responses", false),
            (ProviderId::OpenAi, "POST", "/v1/responses?x=1", false),
            (ProviderId::OpenAi, "POST", "/v1/files", false),
            (ProviderId::OpenAi, "GET", "/v1/organization/users", false),
            (
                ProviderId::OpenAi,
                "POST",
                "//evil.example/v1/responses",
                false,
            ),
            (
                ProviderId::OpenAi,
                "POST",
                ".evil.example/v1/responses",
                false,
            ),
            (
                ProviderId::OpenAiCodex,
                "GET",
                "/backend-api/codex/responses",
                false,
            ),
            (ProviderId::OpenAiCodex, "GET", "/backend-api/me", false),
            (
                ProviderId::OpenAiCodex,
                "GET",
                "/backend-api/conversations",
                false,
            ),
            (
                ProviderId::OpenAiCodex,
                "DELETE",
                "/backend-api/codex/responses",
                false,
            ),
            (
                ProviderId::GoogleAiUltra,
                "GET",
                "/v1beta/interactions:createPerUserQuota",
                false,
            ),
            (ProviderId::Anthropic, "GET", "/v1/messages", false),
            (
                ProviderId::Anthropic,
                "POST",
                "/v1/messages?beta=false",
                false,
            ),
            (
                ProviderId::Anthropic,
                "POST",
                "/v1/messages?beta=true&x=1",
                false,
            ),
            (ProviderId::Anthropic, "POST", "/v1/messages/", false),
            (ProviderId::Anthropic, "POST", "/v1/messages/batches", false),
            (
                ProviderId::Anthropic,
                "POST",
                "/v1/messages/count_tokens",
                false,
            ),
            (ProviderId::Anthropic, "GET", "/v1/models", false),
            (ProviderId::Anthropic, "GET", "/v1/files", false),
            (
                ProviderId::Anthropic,
                "GET",
                "/v1/organizations/api_keys",
                false,
            ),
            (ProviderId::GoogleAiUltra, "POST", "/v1beta/files", false),
            (ProviderId::GoogleAiUltra, "POST", "/v1beta/models", false),
            (
                ProviderId::GoogleAiUltra,
                "POST",
                "/v1beta/interactions:createPerUserQuota?key=x",
                false,
            ),
        ] {
            assert!(
                route(provider, method, target, ws).is_err(),
                "{provider} {method} {target} ws={ws}"
            );
        }
    }
}
