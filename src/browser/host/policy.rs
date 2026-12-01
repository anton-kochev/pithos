//! Which CDP commands Pi may send to the host Chrome. Stateless: tab and
//! session ownership is enforced by `relay`, which consults this first.
//!
//! The boundary is the Mac, not the page. Pi already controls the pages it
//! opens; what it must not get is the host: its files (file: URLs, file
//! inputs, drag-and-drop, download paths), the browser's other tabs, or
//! browser-wide powers such as extensions, permissions and installed apps.
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{collections::HashSet, sync::OnceLock};

const POLICY: &str = include_str!("../../../browser/host/cdp-policy.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    version: u8,
    #[allow(dead_code)]
    about: String,
    domains: Vec<String>,
    methods: Vec<String>,
    sessionless: Vec<String>,
    deny: Vec<String>,
}

struct Policy {
    domains: HashSet<String>,
    methods: HashSet<String>,
    sessionless: HashSet<String>,
    deny: HashSet<String>,
}

fn policy() -> &'static Policy {
    static POLICY_CELL: OnceLock<Policy> = OnceLock::new();
    POLICY_CELL.get_or_init(|| {
        let file: PolicyFile = serde_json::from_str(POLICY).expect("bundled CDP policy");
        assert_eq!(file.version, 1, "bundled CDP policy version");
        Policy {
            domains: file.domains.into_iter().collect(),
            methods: file.methods.into_iter().collect(),
            sessionless: file.sessionless.into_iter().collect(),
            deny: file.deny.into_iter().collect(),
        }
    })
}

/// Browser and Target reach the whole browser; only listed methods pass.
const BROWSER_WIDE: [&str; 2] = ["Browser", "Target"];

#[derive(Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// Forward these params instead of the client's.
    Rewrite(Map<String, Value>),
    Reject(&'static str),
    /// Answer `{}` and drop the client; the human's Chrome stays open.
    CloseBrowser,
}

pub const NOT_ALLOWED: &str = "not allowed by the Pithos host browser policy";
pub const URL_NOT_ALLOWED: &str =
    "only http, https, about:blank and data: URLs may be opened in the host browser";
pub const FLATTEN_ONLY: &str = "only flattened CDP sessions are supported";
pub const FILES_NOT_ALLOWED: &str = "host files cannot be given to pages in the host browser";
pub const SESSION_REQUIRED: &str =
    "send this to one of your tabs' sessions; without a sessionId it reaches every tab";

/// May `method` run without a sessionId? There it runs on the browser
/// target, and page domains such as Fetch, Security, Tracing and Storage then
/// reach every tab, the human's included. Browser and Target methods pass
/// (`decide` admits only the listed ones), and so do the few page-domain
/// methods Playwright sends there: its context cookie calls.
pub fn sessionless(method: &str) -> bool {
    let domain = method.split_once('.').map_or(method, |(domain, _)| domain);
    BROWSER_WIDE.contains(&domain) || policy().sessionless.contains(method)
}

pub fn decide(method: &str, params: &Map<String, Value>) -> Decision {
    let Some((domain, name)) = method.split_once('.') else {
        return Decision::Reject(NOT_ALLOWED);
    };
    let well_formed = !domain.is_empty()
        && !name.is_empty()
        && !name.contains('.')
        && method.len() <= 128
        && method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.');
    let policy = policy();
    let allowed = well_formed
        && !policy.deny.contains(method)
        && (policy.methods.contains(method)
            || (policy.domains.contains(domain) && !BROWSER_WIDE.contains(&domain)));
    if !allowed {
        return Decision::Reject(NOT_ALLOWED);
    }
    match method {
        "Browser.close" => Decision::CloseBrowser,
        // Downloads would write anywhere on the Mac the user can write.
        "Browser.setDownloadBehavior" | "Page.setDownloadBehavior" => {
            let mut params = params.clone();
            params.insert("behavior".into(), "deny".into());
            params.remove("downloadPath");
            Decision::Rewrite(params)
        }
        "Page.navigate" | "Target.createTarget" => match params.get("url") {
            Some(Value::String(url)) if openable(url) => Decision::Allow,
            _ => Decision::Reject(URL_NOT_ALLOWED),
        },
        // Loaded by the browser on a page's behalf: web URLs only.
        "Network.loadNetworkResource" => match params.get("url") {
            Some(Value::String(url)) if web_url(url) => Decision::Allow,
            _ => Decision::Reject(URL_NOT_ALLOWED),
        },
        // An intercepted request may be redirected; keep it on the web.
        "Fetch.continueRequest" => match params.get("url") {
            None => Decision::Allow,
            Some(Value::String(url)) if web_url(url) => Decision::Allow,
            Some(_) => Decision::Reject(URL_NOT_ALLOWED),
        },
        // Non-flattened sessions tunnel commands inside a string param,
        // past this filter. Only flat sessions, addressed by sessionId.
        "Target.setAutoAttach" | "Target.attachToTarget" => {
            if params.get("flatten") == Some(&Value::Bool(true)) {
                Decision::Allow
            } else {
                Decision::Reject(FLATTEN_ONLY)
            }
        }
        // A synthetic drop can carry host file paths into the page.
        "Input.dispatchDragEvent" => {
            let files = params
                .get("data")
                .and_then(|data| data.get("files"))
                .map(|files| files.as_array().is_none_or(|list| !list.is_empty()));
            if files == Some(true) {
                Decision::Reject(FILES_NOT_ALLOWED)
            } else {
                Decision::Allow
            }
        }
        _ => Decision::Allow,
    }
}

/// Parsed the way a browser parses an address bar URL, so whitespace or
/// case tricks cannot smuggle in another scheme.
fn parsed(url: &str) -> Option<url::Url> {
    url::Url::parse(url).ok()
}

pub fn openable(url: &str) -> bool {
    parsed(url).is_some_and(|url| match url.scheme() {
        "http" | "https" | "data" => true,
        "about" => url.path() == "blank",
        _ => false,
    })
}

fn web_url(url: &str) -> bool {
    parsed(url).is_some_and(|url| matches!(url.scheme(), "http" | "https"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }
    fn none() -> Map<String, Value> {
        Map::new()
    }

    #[test]
    fn page_scoped_domains_pass_and_browser_wide_ones_need_a_listed_method() {
        for method in [
            "Runtime.evaluate",
            "Page.captureScreenshot",
            "DOM.getDocument",
            "Input.dispatchMouseEvent",
            "Network.enable",
            "Emulation.setDeviceMetricsOverride",
            "Fetch.enable",
            "Target.getTargets",
            "Browser.getVersion",
        ] {
            assert_eq!(decide(method, &none()), Decision::Allow, "{method}");
        }
        for method in [
            "Browser.grantPermissions",
            "Browser.setPermission",
            "Browser.executeBrowserCommand",
            "Browser.crash",
            "Target.exposeDevToolsProtocol",
            "Target.sendMessageToTarget",
            "Target.createBrowserContext",
            "Target.disposeBrowserContext",
            "Target.setRemoteLocations",
            "Target.attachToBrowserTarget",
            "Extensions.loadUnpacked",
            "PWA.install",
            "Tethering.bind",
            "Cast.startTabMirroring",
            "FileSystem.getDirectory",
            "Autofill.trigger",
            "SystemInfo.getInfo",
            "DOM.setFileInputFiles",
            "Network.continueInterceptedRequest",
            "Network.setRequestInterception",
        ] {
            assert_eq!(
                decide(method, &none()),
                Decision::Reject(NOT_ALLOWED),
                "{method}"
            );
        }
    }

    #[test]
    fn without_a_session_only_browser_target_and_cookie_methods_pass() {
        for method in [
            "Browser.getVersion",
            "Browser.setDownloadBehavior",
            "Target.createTarget",
            "Target.setAutoAttach",
            "Storage.getCookies",
            "Storage.setCookies",
            "Storage.clearCookies",
        ] {
            assert!(sessionless(method), "{method}");
        }
        for method in [
            "Fetch.enable",
            "Fetch.fulfillRequest",
            "Security.setIgnoreCertificateErrors",
            "Tracing.start",
            "IO.read",
            "Storage.clearDataForOrigin",
            "Storage.trackIndexedDBForOrigin",
            "Network.enable",
            "Runtime.evaluate",
            "Page.navigate",
            "",
            "Fetch",
        ] {
            assert!(!sessionless(method), "{method:?}");
        }
        // Every sessionless method is one the policy admits at all.
        for method in &policy().sessionless {
            assert_eq!(decide(method, &none()), Decision::Allow, "{method}");
        }
    }

    #[test]
    fn malformed_method_names_are_refused() {
        for method in [
            "",
            "Runtime",
            ".evaluate",
            "Runtime.",
            "Runtime.evaluate.extra",
            "Runtime.eval uate",
            "Runtime.evaluate\0",
            &format!("Runtime.{}", "a".repeat(200)),
        ] {
            assert_eq!(
                decide(method, &none()),
                Decision::Reject(NOT_ALLOWED),
                "{method:?}"
            );
        }
    }

    #[test]
    fn downloads_are_rewritten_to_deny_without_a_host_path() {
        for method in ["Browser.setDownloadBehavior", "Page.setDownloadBehavior"] {
            let decision = decide(
                method,
                &params(json!({"behavior":"allow","downloadPath":"/Users/x","eventsEnabled":true})),
            );
            assert_eq!(
                decision,
                Decision::Rewrite(params(json!({"behavior":"deny","eventsEnabled":true}))),
                "{method}"
            );
        }
    }

    #[test]
    fn navigation_is_limited_to_web_blank_and_data_urls() {
        for url in [
            "https://example.com/",
            "http://localhost:5000/x?y#z",
            "HTTP://EXAMPLE.COM",
            "about:blank",
            "about:blank#top",
            "data:text/html,<p>hi</p>",
        ] {
            for method in ["Page.navigate", "Target.createTarget"] {
                assert_eq!(
                    decide(method, &params(json!({ "url": url }))),
                    Decision::Allow,
                    "{method} {url}"
                );
            }
        }
        for url in [
            "file:///etc/hosts",
            "FILE:///etc/hosts",
            "  file:///etc/hosts",
            "\tfile:///etc/hosts",
            "fi\nle:///etc/hosts",
            "chrome://settings",
            "chrome-extension://abc/x.html",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com",
            "javascript:alert(1)",
            "blob:https://example.com/uuid",
            "filesystem:https://example.com/temporary/x",
            "about:srcdoc",
            "about:settings",
            "relative/path",
            "",
        ] {
            for method in ["Page.navigate", "Target.createTarget"] {
                assert_eq!(
                    decide(method, &params(json!({ "url": url }))),
                    Decision::Reject(URL_NOT_ALLOWED),
                    "{method} {url:?}"
                );
            }
        }
        for bad in [json!({}), json!({"url": 1}), json!({"url": null})] {
            assert_eq!(
                decide("Page.navigate", &params(bad)),
                Decision::Reject(URL_NOT_ALLOWED)
            );
        }
    }

    #[test]
    fn intercepted_requests_stay_on_the_web() {
        assert_eq!(
            decide("Fetch.continueRequest", &params(json!({"requestId":"1"}))),
            Decision::Allow
        );
        assert_eq!(
            decide(
                "Fetch.continueRequest",
                &params(json!({"requestId":"1","url":"https://example.org/"}))
            ),
            Decision::Allow
        );
        for url in [json!("file:///etc/passwd"), json!("data:,x"), json!(7)] {
            assert_eq!(
                decide(
                    "Fetch.continueRequest",
                    &params(json!({"requestId":"1","url":url}))
                ),
                Decision::Reject(URL_NOT_ALLOWED)
            );
        }
    }

    #[test]
    fn network_resources_load_only_from_the_web() {
        assert_eq!(
            decide(
                "Network.loadNetworkResource",
                &params(json!({"url":"https://example.com/app.js.map","options":{}}))
            ),
            Decision::Allow
        );
        for url in [
            json!("file:///Users/x/.ssh/id_ed25519"),
            json!("data:,x"),
            json!(null),
        ] {
            assert_eq!(
                decide("Network.loadNetworkResource", &params(json!({"url":url}))),
                Decision::Reject(URL_NOT_ALLOWED)
            );
        }
        assert_eq!(
            decide("Network.loadNetworkResource", &none()),
            Decision::Reject(URL_NOT_ALLOWED)
        );
    }

    #[test]
    fn only_flattened_sessions_are_accepted() {
        for method in ["Target.setAutoAttach", "Target.attachToTarget"] {
            assert_eq!(
                decide(method, &params(json!({"flatten": true}))),
                Decision::Allow
            );
            for bad in [
                json!({}),
                json!({"flatten": false}),
                json!({"flatten": "true"}),
            ] {
                assert_eq!(
                    decide(method, &params(bad)),
                    Decision::Reject(FLATTEN_ONLY),
                    "{method}"
                );
            }
        }
    }

    #[test]
    fn synthetic_drops_cannot_carry_host_files() {
        assert_eq!(
            decide(
                "Input.dispatchDragEvent",
                &params(json!({"type":"drop","data":{"items":[],"dragOperationsMask":1}}))
            ),
            Decision::Allow
        );
        assert_eq!(
            decide(
                "Input.dispatchDragEvent",
                &params(
                    json!({"type":"drop","data":{"items":[],"files":[],"dragOperationsMask":1}})
                )
            ),
            Decision::Allow
        );
        for files in [
            json!(["/Users/x/.ssh/id_ed25519"]),
            json!("/etc/hosts"),
            json!(null),
        ] {
            assert_eq!(
                decide(
                    "Input.dispatchDragEvent",
                    &params(
                        json!({"type":"drop","data":{"items":[],"files":files,"dragOperationsMask":1}})
                    )
                ),
                Decision::Reject(FILES_NOT_ALLOWED)
            );
        }
    }

    #[test]
    fn closing_the_browser_only_ends_the_client() {
        assert_eq!(decide("Browser.close", &none()), Decision::CloseBrowser);
    }
}
