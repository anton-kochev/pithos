//! The CDP relay between one Pi client and the host Chrome. No IO: the bridge
//! feeds it text from either side and sends what it returns.
//!
//! Chrome speaks to Pithos alone, over a pipe; Pi speaks to the relay. The
//! relay gives Chrome its own message ids, so a reply meant for an earlier,
//! disconnected client is dropped instead of reaching the next one.
//!
//! Pi sees only tabs it opened, their popups, and frames and workers inside
//! them. The human's own tabs are never shown: when Chrome attaches to one,
//! the relay lets it run on and detaches. If ownership is ever in doubt, a tab
//! is hidden, never shown.
use super::policy::{self, Decision};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Debug, PartialEq)]
pub enum Out {
    /// A message for Chrome's pipe, without the NUL terminator.
    Chrome(String),
    /// A message for the current client.
    Client(String),
    /// Drop the current client.
    CloseClient,
    /// The reply to an awaited internal command.
    Reply(u32, Value),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reply {
    Plain,
    CreateTarget,
    GetTargets,
    AttachToTarget,
}

#[derive(Debug)]
enum Route {
    Client {
        generation: u64,
        id: Value,
        kind: Reply,
    },
    Internal,
    Awaited,
}

#[derive(Debug, Default)]
pub struct Relay {
    next_id: u32,
    routes: HashMap<u32, Route>,
    /// Targets Pi may see: tabs it created, their popups, and children.
    owned_targets: HashSet<String>,
    /// Sessions shown to Pi, with their parent session (None: the browser).
    sessions: HashMap<String, Option<String>>,
    /// The connected client's generation; 0 when none is connected.
    generation: u64,
    last_generation: u64,
    /// Pi's `createTarget` commands awaiting their reply.
    pending_creates: usize,
    /// Chrome may announce a new tab before the reply that names it. While a
    /// create is pending, unknown tabs and their sessions wait here, in order.
    held: Vec<String>,
    held_sessions: HashSet<String>,
}

const SESSION_NOT_FOUND: (i64, &str) = (-32001, "Session with given id not found.");
const NO_TARGET: (i64, &str) = (-32602, "No target with given id found");
const INVALID: (i64, &str) = (-32600, "Invalid request");

impl Relay {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a client. The bridge admits one client at a time.
    pub fn connect(&mut self) -> u64 {
        debug_assert_eq!(self.generation, 0, "one client at a time");
        self.last_generation += 1;
        self.generation = self.last_generation;
        self.generation
    }

    pub fn connected(&self) -> bool {
        self.generation != 0
    }

    /// A new Chrome process: nothing from the old one carries over.
    pub fn chrome_started(&mut self) {
        self.routes.clear();
        self.owned_targets.clear();
        self.sessions.clear();
        self.generation = 0;
        self.pending_creates = 0;
        self.held.clear();
        self.held_sessions.clear();
    }

    fn allocate(&mut self, route: Route) -> u32 {
        // CDP ids are 32-bit; skip ids still awaiting a reply after a wrap.
        loop {
            self.next_id = if self.next_id >= i32::MAX as u32 {
                1
            } else {
                self.next_id + 1
            };
            if !self.routes.contains_key(&self.next_id) {
                break;
            }
        }
        self.routes.insert(self.next_id, route);
        self.next_id
    }

    fn command(
        &mut self,
        route: Route,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> (u32, String) {
        let id = self.allocate(route);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        (id, message.to_string())
    }

    /// A fire-and-forget command from Pithos itself.
    pub fn internal(&mut self, method: &str, params: Value) -> String {
        self.command(Route::Internal, method, params, None).1
    }

    /// A command from Pithos whose reply comes back as [`Out::Reply`].
    pub fn awaited(&mut self, method: &str, params: Value) -> (u32, String) {
        self.command(Route::Awaited, method, params, None)
    }

    /// The client left: stop attaching and detach everything it was shown,
    /// so Chrome's tabs run on and no new tab waits for a debugger.
    pub fn disconnect(&mut self, generation: u64) -> Vec<Out> {
        if generation != self.generation || generation == 0 {
            return Vec::new();
        }
        self.generation = 0;
        // Anything held is no longer anyone's: release it like a human tab.
        self.pending_creates = 0;
        let mut out = Vec::new();
        self.release_held(&mut out);
        out.extend([
            Out::Chrome(self.internal(
                "Target.setAutoAttach",
                json!({"autoAttach": false, "waitForDebuggerOnStart": false, "flatten": true}),
            )),
            Out::Chrome(self.internal("Target.setDiscoverTargets", json!({"discover": false}))),
            Out::Chrome(self.internal(
                "Security.setIgnoreCertificateErrors",
                json!({"ignore": false}),
            )),
        ]);
        let mut top: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, parent)| parent.is_none())
            .map(|(session, _)| session.clone())
            .collect();
        top.sort();
        for session in top {
            out.push(Out::Chrome(self.internal(
                "Target.detachFromTarget",
                json!({"sessionId": session}),
            )));
        }
        // Children go with their parents.
        self.sessions.clear();
        out
    }

    fn error(id: &Value, session: Option<&str>, (code, message): (i64, &str)) -> Out {
        let mut reply = json!({"id": id, "error": {"code": code, "message": message}});
        if let Some(session) = session {
            reply["sessionId"] = session.into();
        }
        Out::Client(reply.to_string())
    }

    fn owned_param(&self, params: &Map<String, Value>, key: &str, required: bool) -> bool {
        match params.get(key) {
            None => !required,
            Some(Value::String(target)) => self.owned_targets.contains(target),
            Some(_) => false,
        }
    }

    pub fn on_client(&mut self, text: &str) -> Vec<Out> {
        if self.generation == 0 {
            return vec![Out::CloseClient];
        }
        let Ok(Value::Object(message)) = serde_json::from_str::<Value>(text) else {
            return vec![Out::CloseClient];
        };
        if message
            .keys()
            .any(|key| !matches!(key.as_str(), "id" | "method" | "params" | "sessionId"))
        {
            return vec![Out::CloseClient];
        }
        let Some(id) = message
            .get("id")
            .filter(|id| id.as_u64().is_some())
            .cloned()
        else {
            return vec![Out::CloseClient];
        };
        let session = match message.get("sessionId") {
            None => None,
            Some(Value::String(session)) => Some(session.as_str()),
            Some(_) => return vec![Self::error(&id, None, INVALID)],
        };
        let Some(Value::String(method)) = message.get("method") else {
            return vec![Self::error(&id, session, INVALID)];
        };
        let params = match message.get("params") {
            None => Map::new(),
            Some(Value::Object(params)) => params.clone(),
            Some(_) => return vec![Self::error(&id, session, INVALID)],
        };
        if let Some(session) = session {
            if !self.sessions.contains_key(session) {
                return vec![Self::error(&id, Some(session), SESSION_NOT_FOUND)];
            }
        }
        let params = match policy::decide(method, &params) {
            Decision::Allow => params,
            Decision::Rewrite(params) => params,
            Decision::Reject(reason) => return vec![Self::error(&id, session, (-32000, reason))],
            Decision::CloseBrowser => {
                let mut reply = json!({"id": id, "result": {}});
                if let Some(session) = session {
                    reply["sessionId"] = session.into();
                }
                return vec![Out::Client(reply.to_string()), Out::CloseClient];
            }
        };
        // Without a session the command runs on the browser target, where
        // page domains (Fetch, Security, Tracing...) reach the human's tabs.
        if session.is_none() && !policy::sessionless(method) {
            return vec![Self::error(&id, None, (-32000, policy::SESSION_REQUIRED))];
        }
        // Browser-wide commands may only name Pi's own targets and sessions.
        let owned = match method.as_str() {
            "Target.attachToTarget" | "Target.activateTarget" | "Target.closeTarget" => {
                self.owned_param(&params, "targetId", true)
            }
            "Target.getTargetInfo" | "Browser.getWindowForTarget" => {
                self.owned_param(&params, "targetId", false)
            }
            "Target.detachFromTarget" => {
                let by_session = params.get("sessionId").map(|value| {
                    value
                        .as_str()
                        .is_some_and(|value| self.sessions.contains_key(value))
                });
                by_session.unwrap_or(true)
                    && self.owned_param(&params, "targetId", false)
                    && (params.contains_key("sessionId") || params.contains_key("targetId"))
            }
            _ => true,
        };
        if !owned {
            return vec![Self::error(&id, session, NO_TARGET)];
        }
        let kind = match method.as_str() {
            "Target.createTarget" => {
                self.pending_creates += 1;
                Reply::CreateTarget
            }
            "Target.getTargets" => Reply::GetTargets,
            "Target.attachToTarget" => Reply::AttachToTarget,
            _ => Reply::Plain,
        };
        let generation = self.generation;
        let (_, text) = self.command(
            Route::Client {
                generation,
                id,
                kind,
            },
            method,
            Value::Object(params),
            session,
        );
        vec![Out::Chrome(text)]
    }

    fn owned_info(&mut self, info: &Value) -> bool {
        let Some(target) = info["targetId"].as_str() else {
            return false;
        };
        if self.owned_targets.contains(target) {
            return true;
        }
        // A popup opened by one of Pi's tabs belongs to Pi.
        let popup = matches!(info["type"].as_str(), Some("page" | "tab"))
            && info["openerId"]
                .as_str()
                .is_some_and(|opener| self.owned_targets.contains(opener));
        if popup {
            self.owned_targets.insert(target.to_owned());
        }
        popup
    }

    pub fn on_chrome(&mut self, text: &str) -> Vec<Out> {
        let mut out = Vec::new();
        self.process(text, &mut out);
        out
    }

    fn process(&mut self, text: &str, out: &mut Vec<Out>) {
        let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if let Some(id) = message.get("id") {
            let Some(id) = id.as_u64().and_then(|id| u32::try_from(id).ok()) else {
                return;
            };
            match self.routes.remove(&id) {
                None | Some(Route::Internal) => {}
                Some(Route::Awaited) => out.push(Out::Reply(id, Value::Object(message))),
                Some(Route::Client {
                    generation,
                    id,
                    kind,
                }) => {
                    if kind == Reply::CreateTarget {
                        self.pending_creates = self.pending_creates.saturating_sub(1);
                    }
                    if generation != self.generation {
                        return;
                    }
                    self.reply(&mut message, kind);
                    if kind == Reply::CreateTarget {
                        // Show Pi its new tab before the reply naming it.
                        self.release_held(out);
                    }
                    message.insert("id".into(), id);
                    out.push(Out::Client(Value::Object(message).to_string()));
                }
            }
            return;
        }
        let session = message
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(session) = &session {
            if self.held_sessions.contains(session) {
                self.held.push(text.to_owned());
                return;
            }
            if !self.sessions.contains_key(session) {
                // Chatter from a session Pi was never shown.
                return;
            }
        }
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let connected = self.connected();
        match method {
            "Target.attachedToTarget" => self.attached(session, &params, text, out),
            "Target.detachedFromTarget" => {
                if let Some(child) = params["sessionId"].as_str() {
                    if self.sessions.remove(child).is_some() && connected {
                        out.push(Out::Client(text.to_owned()));
                    }
                }
            }
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let info = &params["targetInfo"];
                if self.owned_info(info) {
                    if connected {
                        out.push(Out::Client(text.to_owned()));
                    }
                } else if self.pending_creates > 0 && Self::top_level(info) {
                    self.held.push(text.to_owned());
                }
            }
            "Target.targetDestroyed" | "Target.targetCrashed" => {
                let owned = params["targetId"]
                    .as_str()
                    .is_some_and(|target| self.owned_targets.contains(target));
                if method == "Target.targetDestroyed" {
                    if let Some(target) = params["targetId"].as_str() {
                        self.owned_targets.remove(target);
                    }
                }
                if owned && connected {
                    out.push(Out::Client(text.to_owned()));
                }
            }
            // Only flattened sessions are allowed; nothing tunnels.
            "Target.receivedMessageFromTarget" => {}
            // A session-less event comes from the browser target and may
            // describe any tab, e.g. Fetch.requestPaused from browser-wide
            // interception. Of those, only Browser's own (downloads) pass.
            _ if connected && (session.is_some() || method.starts_with("Browser.")) => {
                out.push(Out::Client(text.to_owned()))
            }
            _ => {}
        }
    }

    fn top_level(info: &Value) -> bool {
        matches!(info["type"].as_str(), Some("page" | "tab"))
    }

    /// Decide held messages again, now that a create has been answered.
    fn release_held(&mut self, out: &mut Vec<Out>) {
        if self.held.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held);
        self.held_sessions.clear();
        for text in held {
            self.process(&text, out);
        }
    }

    fn reply(&mut self, message: &mut Map<String, Value>, kind: Reply) {
        let Some(result) = message.get_mut("result") else {
            return;
        };
        match kind {
            Reply::Plain => {}
            Reply::CreateTarget => {
                if let Some(target) = result["targetId"].as_str() {
                    self.owned_targets.insert(target.to_owned());
                }
            }
            Reply::AttachToTarget => {
                if let Some(session) = result["sessionId"].as_str() {
                    self.sessions.insert(session.to_owned(), None);
                }
            }
            Reply::GetTargets => {
                if let Some(infos) = result.get_mut("targetInfos").and_then(Value::as_array_mut) {
                    let kept: Vec<Value> = infos
                        .drain(..)
                        .filter(|info| {
                            info["targetId"]
                                .as_str()
                                .is_some_and(|target| self.owned_targets.contains(target))
                        })
                        .collect();
                    *infos = kept;
                }
            }
        }
    }

    fn attached(&mut self, parent: Option<String>, params: &Value, text: &str, out: &mut Vec<Out>) {
        let Some(child) = params["sessionId"].as_str() else {
            return;
        };
        let info = &params["targetInfo"];
        let top_level = Self::top_level(info);
        // Tabs are Pi's by identity. Frames and workers are Pi's when they
        // attach through one of Pi's own sessions.
        let owned = self.connected()
            && if top_level {
                self.owned_info(info)
            } else {
                parent.is_some()
            };
        if owned {
            if let Some(target) = info["targetId"].as_str() {
                self.owned_targets.insert(target.to_owned());
            }
            self.sessions.insert(child.to_owned(), parent);
            out.push(Out::Client(text.to_owned()));
            return;
        }
        if top_level && self.connected() && self.pending_creates > 0 {
            // Possibly the tab Pi is creating; decide when its reply lands.
            self.held_sessions.insert(child.to_owned());
            self.held.push(text.to_owned());
            return;
        }
        // Not Pi's: let it run on if Chrome paused it for us, then let go.
        if params["waitingForDebugger"] == true {
            out.push(Out::Chrome(
                self.command(
                    Route::Internal,
                    "Runtime.runIfWaitingForDebugger",
                    json!({}),
                    Some(child),
                )
                .1,
            ));
        }
        out.push(Out::Chrome(
            self.command(
                Route::Internal,
                "Target.detachFromTarget",
                json!({"sessionId": child}),
                parent.as_deref(),
            )
            .1,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(out: &Out) -> Value {
        match out {
            Out::Chrome(text) | Out::Client(text) => serde_json::from_str(text).unwrap(),
            Out::Reply(_, value) => value.clone(),
            Out::CloseClient => Value::Null,
        }
    }
    fn chrome(outs: &[Out]) -> Vec<Value> {
        outs.iter()
            .filter(|out| matches!(out, Out::Chrome(_)))
            .map(value)
            .collect()
    }
    fn client(outs: &[Out]) -> Vec<Value> {
        outs.iter()
            .filter(|out| matches!(out, Out::Client(_)))
            .map(value)
            .collect()
    }
    /// Send a client command and return the id Chrome sees.
    fn forward(relay: &mut Relay, message: Value) -> u64 {
        let outs = relay.on_client(&message.to_string());
        let sent = chrome(&outs);
        assert_eq!(sent.len(), 1, "{outs:?}");
        assert_eq!(sent[0]["method"], message["method"]);
        sent[0]["id"].as_u64().unwrap()
    }
    fn respond(relay: &mut Relay, id: u64, result: Value) -> Vec<Out> {
        relay.on_chrome(&json!({"id": id, "result": result}).to_string())
    }
    fn attached(
        session: &str,
        target: &str,
        kind: &str,
        opener: Option<&str>,
        parent: Option<&str>,
        waiting: bool,
    ) -> String {
        let mut info =
            json!({"targetId": target, "type": kind, "url": "", "title": "", "attached": true});
        if let Some(opener) = opener {
            info["openerId"] = opener.into();
        }
        let mut event = json!({"method": "Target.attachedToTarget", "params": {"sessionId": session, "targetInfo": info, "waitingForDebugger": waiting}});
        if let Some(parent) = parent {
            event["sessionId"] = parent.into();
        }
        event.to_string()
    }
    /// A client that created tab P and was attached to it as session S.
    fn with_tab() -> Relay {
        let mut relay = Relay::new();
        relay.connect();
        let id = forward(
            &mut relay,
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        let reply = client(&respond(&mut relay, id, json!({"targetId": "P"})));
        assert_eq!(reply, [json!({"id": 1, "result": {"targetId": "P"}})]);
        let shown = relay.on_chrome(&attached("S", "P", "page", None, None, true));
        assert_eq!(client(&shown).len(), 1);
        relay
    }

    #[test]
    fn ids_are_remapped_both_ways() {
        let mut relay = Relay::new();
        relay.connect();
        let id = forward(
            &mut relay,
            json!({"id": 77, "method": "Browser.getVersion"}),
        );
        assert_ne!(id, 77);
        let reply = client(&respond(&mut relay, id, json!({"product": "Chrome/1"})));
        assert_eq!(
            reply,
            [json!({"id": 77, "result": {"product": "Chrome/1"}})]
        );
        // A second reply for the same id is not delivered twice.
        assert!(respond(&mut relay, id, json!({})).is_empty());
    }

    #[test]
    fn replies_for_a_previous_client_never_reach_the_next() {
        let mut relay = Relay::new();
        let first = relay.connect();
        let id = forward(&mut relay, json!({"id": 1, "method": "Browser.getVersion"}));
        relay.disconnect(first);
        relay.connect();
        assert!(respond(&mut relay, id, json!({"result": {}})).is_empty());
    }

    #[test]
    fn the_humans_tabs_are_hidden_resumed_and_released() {
        let mut relay = with_tab();
        // Existing human tab H: never shown, released without resuming.
        let outs = relay.on_chrome(&attached("SH", "H", "page", None, None, false));
        assert!(client(&outs).is_empty());
        let sent = chrome(&outs);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "Target.detachFromTarget");
        assert_eq!(sent[0]["params"], json!({"sessionId": "SH"}));
        // A tab the human opens while Pi is attached waits for a debugger.
        let outs = relay.on_chrome(&attached("SN", "N", "page", None, None, true));
        let sent = chrome(&outs);
        assert_eq!(sent[0]["method"], "Runtime.runIfWaitingForDebugger");
        assert_eq!(sent[0]["sessionId"], "SN");
        assert_eq!(sent[1]["method"], "Target.detachFromTarget");
        // A popup from the human's tab is not Pi's either.
        let outs = relay.on_chrome(&attached("SX", "X", "page", Some("H"), None, true));
        assert!(client(&outs).is_empty());
        // Chatter on a hidden session never reaches Pi.
        let outs = relay.on_chrome(
            &json!({"sessionId": "SH", "method": "Page.loadEventFired", "params": {}}).to_string(),
        );
        assert!(outs.is_empty());
    }

    #[test]
    fn pi_popups_frames_and_workers_are_shown() {
        let mut relay = with_tab();
        let popup = relay.on_chrome(&attached("SP2", "P2", "page", Some("P"), None, true));
        assert_eq!(client(&popup).len(), 1);
        let frame = relay.on_chrome(&attached("SF", "F", "iframe", None, Some("S"), true));
        assert_eq!(client(&frame).len(), 1);
        let worker = relay.on_chrome(&attached("SW", "W", "worker", None, Some("SF"), false));
        assert_eq!(client(&worker).len(), 1);
        // A browser-level worker (service worker of any site) is not Pi's.
        let sw = relay.on_chrome(&attached("SSW", "SW1", "service_worker", None, None, false));
        assert!(client(&sw).is_empty());
        // Events on Pi's sessions flow.
        let event = relay.on_chrome(
            &json!({"sessionId": "SF", "method": "Runtime.executionContextCreated", "params": {}})
                .to_string(),
        );
        assert_eq!(client(&event).len(), 1);
    }

    #[test]
    fn target_listings_and_events_show_only_pi_targets() {
        let mut relay = with_tab();
        let id = forward(&mut relay, json!({"id": 5, "method": "Target.getTargets"}));
        let reply = client(&respond(
            &mut relay,
            id,
            json!({"targetInfos": [
                {"targetId": "P", "type": "page"},
                {"targetId": "H", "type": "page"},
                {"targetId": "B", "type": "browser"}
            ]}),
        ));
        assert_eq!(
            reply[0]["result"]["targetInfos"],
            json!([{"targetId": "P", "type": "page"}])
        );
        for (method, params, shown) in [
            (
                "Target.targetCreated",
                json!({"targetInfo": {"targetId": "H2", "type": "page"}}),
                false,
            ),
            (
                "Target.targetCreated",
                json!({"targetInfo": {"targetId": "P3", "type": "page", "openerId": "P"}}),
                true,
            ),
            (
                "Target.targetInfoChanged",
                json!({"targetInfo": {"targetId": "H", "type": "page", "url": "https://bank.example/"}}),
                false,
            ),
            (
                "Target.targetInfoChanged",
                json!({"targetInfo": {"targetId": "P", "type": "page"}}),
                true,
            ),
            ("Target.targetDestroyed", json!({"targetId": "H"}), false),
            ("Target.targetDestroyed", json!({"targetId": "P3"}), true),
        ] {
            let outs = relay.on_chrome(&json!({"method": method, "params": params}).to_string());
            assert_eq!(client(&outs).len(), usize::from(shown), "{method} {params}");
        }
    }

    #[test]
    fn commands_may_name_only_pi_targets_and_sessions() {
        let mut relay = with_tab();
        for (message, ok) in [
            (
                json!({"id": 1, "method": "Target.closeTarget", "params": {"targetId": "P"}}),
                true,
            ),
            (
                json!({"id": 2, "method": "Target.closeTarget", "params": {"targetId": "H"}}),
                false,
            ),
            (
                json!({"id": 3, "method": "Target.attachToTarget", "params": {"targetId": "H", "flatten": true}}),
                false,
            ),
            (
                json!({"id": 4, "method": "Target.activateTarget", "params": {"targetId": "H"}}),
                false,
            ),
            (
                json!({"id": 5, "method": "Target.getTargetInfo", "params": {"targetId": "H"}}),
                false,
            ),
            (json!({"id": 6, "method": "Target.getTargetInfo"}), true),
            (
                json!({"id": 7, "method": "Browser.getWindowForTarget", "params": {"targetId": "H"}}),
                false,
            ),
            (
                json!({"id": 8, "method": "Target.detachFromTarget", "params": {"sessionId": "SH"}}),
                false,
            ),
            (
                json!({"id": 9, "method": "Target.detachFromTarget", "params": {"sessionId": "S"}}),
                true,
            ),
            (
                json!({"id": 10, "method": "Target.detachFromTarget"}),
                false,
            ),
            (
                json!({"id": 11, "method": "Runtime.evaluate", "sessionId": "SH", "params": {}}),
                false,
            ),
            (
                json!({"id": 12, "method": "Runtime.evaluate", "sessionId": "S", "params": {}}),
                true,
            ),
        ] {
            let outs = relay.on_client(&message.to_string());
            if ok {
                assert_eq!(chrome(&outs).len(), 1, "{message}");
            } else {
                assert!(chrome(&outs).is_empty(), "{message}");
                assert!(client(&outs)[0]["error"]["code"].is_i64(), "{message}");
            }
        }
    }

    #[test]
    fn policy_rejections_and_browser_close_answer_without_reaching_chrome() {
        let mut relay = with_tab();
        let outs = relay.on_client(&json!({"id": 3, "sessionId": "S", "method": "Page.navigate", "params": {"url": "file:///etc/hosts"}}).to_string());
        assert!(chrome(&outs).is_empty());
        let reply = &client(&outs)[0];
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["sessionId"], "S");
        assert_eq!(reply["error"]["message"], policy::URL_NOT_ALLOWED);
        let outs = relay.on_client(&json!({"id": 4, "method": "Browser.close"}).to_string());
        assert!(chrome(&outs).is_empty());
        assert_eq!(client(&outs), [json!({"id": 4, "result": {}})]);
        assert_eq!(outs.last(), Some(&Out::CloseClient));
        let outs = relay.on_client(&json!({"id": 5, "method": "Browser.setDownloadBehavior", "params": {"behavior": "allow", "downloadPath": "/Users/x"}}).to_string());
        assert_eq!(chrome(&outs)[0]["params"], json!({"behavior": "deny"}));
    }

    #[test]
    fn page_domains_never_reach_the_browser_target() {
        let mut relay = with_tab();
        // Browser-wide interception, TLS bypass or tracing would reach the
        // human's tabs: refused without reaching Chrome.
        for method in [
            "Fetch.enable",
            "Security.setIgnoreCertificateErrors",
            "Tracing.start",
            "Storage.clearDataForOrigin",
            "Runtime.evaluate",
        ] {
            let outs =
                relay.on_client(&json!({"id": 1, "method": method, "params": {}}).to_string());
            assert!(chrome(&outs).is_empty(), "{method}");
            let reply = &client(&outs)[0];
            assert_eq!(
                reply["error"]["message"],
                policy::SESSION_REQUIRED,
                "{method}"
            );
            assert!(reply.get("sessionId").is_none(), "{method}");
        }
        // The same domains still work in Pi's own tab, and cookie calls (as
        // Playwright sends them) on the browser target.
        forward(
            &mut relay,
            json!({"id": 2, "sessionId": "S", "method": "Fetch.enable", "params": {}}),
        );
        forward(
            &mut relay,
            json!({"id": 3, "method": "Storage.getCookies", "params": {}}),
        );
        // Events from the browser target are dropped, except Browser's own.
        for (event, shown) in [
            (
                json!({"method": "Fetch.requestPaused", "params": {"requestId": "1"}}),
                false,
            ),
            (
                json!({"method": "Tracing.dataCollected", "params": {"value": []}}),
                false,
            ),
            (
                json!({"method": "Browser.downloadWillBegin", "params": {}}),
                true,
            ),
            (
                json!({"sessionId": "S", "method": "Fetch.requestPaused", "params": {"requestId": "2"}}),
                true,
            ),
        ] {
            let outs = relay.on_chrome(&event.to_string());
            assert_eq!(client(&outs).len(), usize::from(shown), "{event}");
        }
    }

    #[test]
    fn malformed_client_messages_drop_the_client() {
        let mut relay = Relay::new();
        relay.connect();
        for text in [
            "not json".to_owned(),
            "[]".to_owned(),
            json!({"method": "Runtime.evaluate"}).to_string(),
            json!({"id": -1, "method": "Runtime.evaluate"}).to_string(),
            json!({"id": "1", "method": "Runtime.evaluate"}).to_string(),
            json!({"id": 1, "method": "Runtime.evaluate", "extra": 1}).to_string(),
        ] {
            assert_eq!(relay.on_client(&text), [Out::CloseClient], "{text}");
        }
        for message in [
            json!({"id": 1, "method": 5}),
            json!({"id": 1, "method": "Runtime.evaluate", "params": []}),
            json!({"id": 1, "method": "Runtime.evaluate", "sessionId": 1}),
        ] {
            let outs = relay.on_client(&message.to_string());
            assert_eq!(client(&outs)[0]["error"]["code"], -32600, "{message}");
        }
    }

    #[test]
    fn disconnect_stops_attaching_and_releases_every_session() {
        let mut relay = with_tab();
        relay.on_chrome(&attached("SF", "F", "iframe", None, Some("S"), false));
        let generation = relay.generation;
        let sent = chrome(&relay.disconnect(generation));
        assert_eq!(sent[0]["method"], "Target.setAutoAttach");
        assert_eq!(sent[0]["params"]["autoAttach"], false);
        assert_eq!(sent[0]["params"]["waitForDebuggerOnStart"], false);
        assert_eq!(sent[1]["method"], "Target.setDiscoverTargets");
        assert_eq!(sent[2]["method"], "Security.setIgnoreCertificateErrors");
        // Only the top-level session; the frame goes with it.
        let detached: Vec<_> = sent[3..]
            .iter()
            .map(|m| m["params"]["sessionId"].clone())
            .collect();
        assert_eq!(detached, [json!("S")]);
        assert!(!relay.connected());
        // Nothing reaches a departed client; new tabs are released.
        assert!(
            relay
                .on_chrome(&json!({"method": "Page.loadEventFired", "params": {}}).to_string())
                .is_empty()
        );
        let outs = relay.on_chrome(&attached("SP", "P", "page", None, None, true));
        assert!(client(&outs).is_empty());
        assert_eq!(chrome(&outs).len(), 2);
        // A stale or repeated disconnect does nothing.
        assert!(relay.disconnect(generation).is_empty());
    }

    #[test]
    fn pi_keeps_its_tabs_across_reconnects_but_not_across_chrome_restarts() {
        let mut relay = with_tab();
        let generation = relay.generation;
        relay.disconnect(generation);
        relay.connect();
        let outs = relay.on_chrome(&attached("S2", "P", "page", None, None, false));
        assert_eq!(client(&outs).len(), 1);
        relay.chrome_started();
        relay.connect();
        let outs = relay.on_chrome(&attached("S3", "P", "page", None, None, false));
        assert!(client(&outs).is_empty());
    }

    #[test]
    fn awaited_and_internal_commands_never_reach_the_client() {
        let mut relay = Relay::new();
        relay.connect();
        let (id, text) = relay.awaited("Browser.getVersion", json!({}));
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["id"], id);
        let outs = respond(&mut relay, u64::from(id), json!({"product": "Chrome/1"}));
        assert!(matches!(&outs[..], [Out::Reply(reply, _)] if *reply == id));
        let text = relay.internal("Target.setDiscoverTargets", json!({"discover": false}));
        let internal = serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_u64()
            .unwrap();
        assert!(respond(&mut relay, internal, json!({})).is_empty());
    }

    #[test]
    fn ids_wrap_within_32_bits_and_skip_pending_ones() {
        let mut relay = Relay::new();
        relay.next_id = i32::MAX as u32 - 1;
        let (a, _) = relay.awaited("Browser.getVersion", json!({}));
        let (b, _) = relay.awaited("Browser.getVersion", json!({}));
        assert_eq!(a, i32::MAX as u32);
        assert_eq!(b, 1);
        relay.next_id = 0;
        let (c, _) = relay.awaited("Browser.getVersion", json!({}));
        assert_eq!(c, 2, "id 1 is still pending");
    }

    #[test]
    fn a_new_tab_announced_before_its_create_reply_is_still_pis() {
        let mut relay = Relay::new();
        relay.connect();
        let id = forward(
            &mut relay,
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        // Chrome attaches first, then the tab's session speaks, then a human
        // tab appears, all before the reply.
        assert!(
            relay
                .on_chrome(&attached("S", "P", "page", None, None, true))
                .is_empty()
        );
        assert!(relay.on_chrome(&json!({"sessionId": "S", "method": "Inspector.targetReloadedAfterCrash", "params": {}}).to_string()).is_empty());
        assert!(
            relay
                .on_chrome(&attached("SH", "H", "page", None, None, true))
                .is_empty()
        );
        let outs = respond(&mut relay, id, json!({"targetId": "P"}));
        let shown = client(&outs);
        assert_eq!(shown.len(), 3, "{outs:?}");
        assert_eq!(shown[0]["method"], "Target.attachedToTarget");
        assert_eq!(shown[1]["sessionId"], "S");
        assert_eq!(shown[2], json!({"id": 1, "result": {"targetId": "P"}}));
        // The human tab was resumed and released, not shown.
        let sent = chrome(&outs);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["sessionId"], "SH");
        assert_eq!(sent[1]["params"]["sessionId"], "SH");
        assert!(relay.sessions.contains_key("S") && !relay.sessions.contains_key("SH"));
    }

    #[test]
    fn a_failed_create_or_a_departing_client_releases_held_tabs() {
        let mut relay = Relay::new();
        relay.connect();
        let id = forward(
            &mut relay,
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        assert!(
            relay
                .on_chrome(&attached("SH", "H", "page", None, None, true))
                .is_empty()
        );
        let outs = relay
            .on_chrome(&json!({"id": id, "error": {"code": -32000, "message": "x"}}).to_string());
        assert_eq!(client(&outs).len(), 1);
        assert_eq!(chrome(&outs).len(), 2, "held human tab released");

        let generation = relay.generation;
        forward(
            &mut relay,
            json!({"id": 2, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        assert!(
            relay
                .on_chrome(&attached("SH2", "H2", "page", None, None, true))
                .is_empty()
        );
        let sent = chrome(&relay.disconnect(generation));
        assert_eq!(sent[0]["method"], "Runtime.runIfWaitingForDebugger");
        assert_eq!(sent[1]["method"], "Target.detachFromTarget");
        assert_eq!(sent[2]["method"], "Target.setAutoAttach");
    }
}
