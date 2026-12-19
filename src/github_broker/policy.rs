//! What a run may do with the host's GitHub token. Pure functions only: the
//! proxy asks, these answer. Anything not named here is denied.

/// Branch patterns a run may push to. A pattern is a branch name, or a
/// prefix followed by one trailing `*`.
#[derive(Debug, Clone)]
pub(crate) struct PushRules {
    patterns: Vec<String>,
}

impl PushRules {
    pub(crate) fn new(patterns: Vec<String>) -> Self {
        Self { patterns }
    }

    fn allows_branch(&self, branch: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => branch.len() > prefix.len() && branch.starts_with(prefix),
                None => branch == pattern,
            })
    }

    fn describe(&self) -> String {
        if self.patterns.is_empty() {
            "none (github.push_branches in .pithos is empty)".into()
        } else {
            self.patterns.join(", ")
        }
    }
}

// ---------------------------------------------------------------- git

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitRoute {
    /// `GET …/info/refs?service=…`: the ref list for a fetch or a push.
    Advertise,
    /// `POST …/git-upload-pack`: a fetch.
    UploadPack,
    /// `POST …/git-receive-pack`: a push, checked ref by ref.
    ReceivePack,
}

/// Classify a request to `github.com`. Only Git smart HTTP is allowed; the
/// web UI, archives and LFS are not.
/// An origin-form request target (`/path?query`): nothing that could turn
/// `{base}{target}` into a different host once the token is attached.
pub(crate) fn origin_form(target: &str) -> bool {
    target.starts_with('/')
        && !target.starts_with("//")
        && target
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
}

pub(crate) fn git_route(method: &str, target: &str) -> Result<GitRoute, String> {
    let deny = || {
        Err(format!(
            "only git fetch and push are allowed on github.com, not {method} {}",
            path_of(target)
        ))
    };
    if !origin_form(target) {
        return Err("malformed request target".into());
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let Some(rest) = path.strip_prefix('/') else {
        return deny();
    };
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.len() < 3 || !repo_segment(segments[0]) || !repo_segment(segments[1]) {
        return deny();
    }
    match (method, &segments[2..], query) {
        ("GET", ["info", "refs"], Some("service=git-upload-pack" | "service=git-receive-pack")) => {
            Ok(GitRoute::Advertise)
        }
        ("POST", ["git-upload-pack"], None) => Ok(GitRoute::UploadPack),
        ("POST", ["git-receive-pack"], None) => Ok(GitRoute::ReceivePack),
        _ => deny(),
    }
}

fn repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn path_of(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

/// One `old new ref` line of a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PushCommand {
    pub(crate) old: String,
    pub(crate) new: String,
    pub(crate) refname: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PushParse {
    /// The command list isn't complete yet; read more of the body.
    NeedMore,
    /// `consumed` bytes hold the commands and their closing flush packet.
    Done {
        commands: Vec<PushCommand>,
        capabilities: Vec<String>,
        consumed: usize,
    },
    Invalid(&'static str),
}

/// Parse the pkt-line command list at the start of a receive-pack body
/// (git's length-prefixed packets, ended by a `0000` flush packet).
pub(crate) fn parse_push_commands(buf: &[u8]) -> PushParse {
    let mut at = 0;
    let mut commands = Vec::new();
    let mut capabilities = Vec::new();
    loop {
        let Some(header) = buf.get(at..at + 4) else {
            return PushParse::NeedMore;
        };
        let Some(length) = std::str::from_utf8(header)
            .ok()
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| usize::from_str_radix(h, 16).ok())
        else {
            return PushParse::Invalid("malformed pkt-line length");
        };
        if length == 0 {
            return PushParse::Done {
                commands,
                capabilities,
                consumed: at + 4,
            };
        }
        if length < 4 {
            return PushParse::Invalid("unexpected special packet in push commands");
        }
        let Some(payload) = buf.get(at + 4..at + length) else {
            return PushParse::NeedMore;
        };
        at += length;
        let payload = payload.strip_suffix(b"\n").unwrap_or(payload);
        let (line, caps) = match payload.iter().position(|b| *b == 0) {
            Some(nul) => (&payload[..nul], Some(&payload[nul + 1..])),
            None => (payload, None),
        };
        let Ok(line) = std::str::from_utf8(line) else {
            return PushParse::Invalid("push command is not UTF-8");
        };
        if line.starts_with("shallow ") && caps.is_none() && commands.is_empty() {
            continue;
        }
        if line.starts_with("push-cert") {
            return PushParse::Invalid("signed pushes are not supported");
        }
        if let Some(caps) = caps {
            if !commands.is_empty() {
                return PushParse::Invalid("capabilities after the first push command");
            }
            let Ok(caps) = std::str::from_utf8(caps) else {
                return PushParse::Invalid("push capabilities are not UTF-8");
            };
            capabilities = caps
                .split(' ')
                .filter(|c| !c.is_empty())
                .map(String::from)
                .collect();
        }
        let mut parts = line.splitn(3, ' ');
        let (Some(old), Some(new), Some(refname)) = (parts.next(), parts.next(), parts.next())
        else {
            return PushParse::Invalid("malformed push command");
        };
        if !object_id(old) || !object_id(new) || old.len() != new.len() || refname.is_empty() {
            return PushParse::Invalid("malformed push command");
        }
        commands.push(PushCommand {
            old: old.into(),
            new: new.into(),
            refname: refname.into(),
        });
    }
}

fn object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Per ref: `None` when allowed, else the reason it's refused.
pub(crate) fn check_push(rules: &PushRules, commands: &[PushCommand]) -> Vec<Option<String>> {
    commands
        .iter()
        .map(|command| {
            let Some(branch) = command.refname.strip_prefix("refs/heads/") else {
                return Some("pithos: only branches can be pushed (no tags or other refs)".into());
            };
            if command.new.bytes().all(|b| b == b'0') {
                return Some("pithos: deleting branches is not allowed".into());
            }
            if !rules.allows_branch(branch) {
                return Some(format!(
                    "pithos: only these branches can be pushed: {}",
                    rules.describe()
                ));
            }
            None
        })
        .collect()
}

/// A receive-pack result that rejects every ref, so git prints the reason
/// next to each one. `None` when the client did not ask for `report-status`.
pub(crate) fn push_rejection(
    capabilities: &[String],
    commands: &[PushCommand],
    verdicts: &[Option<String>],
) -> Option<Vec<u8>> {
    let has = |name: &str| capabilities.iter().any(|c| c == name);
    if !has("report-status") && !has("report-status-v2") {
        return None;
    }
    let mut report = pkt(b"unpack ok\n");
    for (command, verdict) in commands.iter().zip(verdicts) {
        let reason = verdict
            .as_deref()
            .unwrap_or("pithos: rejected because another ref in this push was refused");
        let line = format!("ng {} {reason}\n", command.refname);
        if line.len() > 65516 {
            return None;
        }
        report.extend(pkt(line.as_bytes()));
    }
    report.extend_from_slice(b"0000");
    let band_size = if has("side-band-64k") {
        65515
    } else if has("side-band") {
        995
    } else {
        return Some(report);
    };
    let mut body = Vec::new();
    for chunk in report.chunks(band_size) {
        let mut packet = vec![1];
        packet.extend_from_slice(chunk);
        body.extend(pkt(&packet));
    }
    body.extend_from_slice(b"0000");
    Some(body)
}

fn pkt(payload: &[u8]) -> Vec<u8> {
    let mut packet = format!("{:04x}", payload.len() + 4).into_bytes();
    packet.extend_from_slice(payload);
    packet
}

// ---------------------------------------------------------------- REST

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiRoute {
    Pass,
    /// `POST /graphql`: the body decides.
    Graphql,
}

/// Writes the REST API allows. `*` is any one segment, `#` a number.
const REST_WRITES: &[(&str, &str)] = &[
    ("POST", "repos/*/*/pulls"),
    ("PATCH", "repos/*/*/pulls/#"),
    ("POST", "repos/*/*/pulls/#/reviews"),
    ("PUT", "repos/*/*/pulls/#/reviews/#"),
    ("POST", "repos/*/*/pulls/#/reviews/#/events"),
    ("POST", "repos/*/*/pulls/#/comments"),
    ("POST", "repos/*/*/pulls/#/comments/#/replies"),
    ("PATCH", "repos/*/*/pulls/comments/#"),
    ("POST", "repos/*/*/pulls/comments/#/reactions"),
    ("POST", "repos/*/*/pulls/#/requested_reviewers"),
    ("DELETE", "repos/*/*/pulls/#/requested_reviewers"),
    ("POST", "repos/*/*/issues"),
    ("PATCH", "repos/*/*/issues/#"),
    ("POST", "repos/*/*/issues/#/comments"),
    ("PATCH", "repos/*/*/issues/comments/#"),
    ("POST", "repos/*/*/issues/comments/#/reactions"),
    ("POST", "repos/*/*/issues/#/reactions"),
    ("POST", "repos/*/*/issues/#/labels"),
    ("PUT", "repos/*/*/issues/#/labels"),
    ("DELETE", "repos/*/*/issues/#/labels"),
    ("DELETE", "repos/*/*/issues/#/labels/*"),
    ("POST", "repos/*/*/issues/#/assignees"),
    ("DELETE", "repos/*/*/issues/#/assignees"),
];

/// Classify a request to `api.github.com`. Reads pass; writes only for
/// pull requests, issues, comments, reviews, reviewers, labels and
/// assignees. Merging, branch updates, contents, refs, settings, secrets,
/// hooks, keys and Actions are all outside the list.
pub(crate) fn api_route(method: &str, target: &str) -> Result<ApiRoute, String> {
    if !origin_form(target) {
        return Err("malformed request target".into());
    }
    let path = path_of(target);
    if matches!(method, "GET" | "HEAD") {
        return Ok(ApiRoute::Pass);
    }
    let deny = || Err(format!("{method} {path} is not allowed on api.github.com"));
    // Refuse anything a router might read differently from these checks.
    let Some(rest) = path.strip_prefix('/') else {
        return deny();
    };
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| {
        s.is_empty()
            || *s == "."
            || *s == ".."
            || !s
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'%' && b != b'\\')
    }) {
        return deny();
    }
    // The whole GraphQL request must be in the checked body.
    if method == "POST" && target == "/graphql" {
        return Ok(ApiRoute::Graphql);
    }
    let allowed = REST_WRITES.iter().any(|(m, pattern)| {
        *m == method && {
            let parts: Vec<&str> = pattern.split('/').collect();
            parts.len() == segments.len()
                && parts.iter().zip(&segments).all(|(p, s)| match *p {
                    "*" => true,
                    "#" => s.bytes().all(|b| b.is_ascii_digit()),
                    literal => literal == *s,
                })
        }
    });
    if allowed { Ok(ApiRoute::Pass) } else { deny() }
}

// ---------------------------------------------------------------- GraphQL

/// Mutations `gh` uses for pull requests and issues. Merging, auto-merge,
/// branch updates, refs, commits, files and repository settings are not here.
const GRAPHQL_MUTATIONS: &[&str] = &[
    "__typename",
    "addAssigneesToAssignable",
    "addComment",
    "addLabelsToLabelable",
    "addPullRequestReview",
    "addPullRequestReviewComment",
    "addPullRequestReviewThread",
    "addPullRequestReviewThreadReply",
    "addReaction",
    "closeIssue",
    "closePullRequest",
    "convertPullRequestToDraft",
    "createIssue",
    "createPullRequest",
    "markPullRequestReadyForReview",
    "removeAssigneesFromAssignable",
    "removeLabelsFromLabelable",
    "removeReaction",
    "reopenIssue",
    "reopenPullRequest",
    "requestReviews",
    "resolveReviewThread",
    "submitPullRequestReview",
    "unresolveReviewThread",
    "updateIssue",
    "updateIssueComment",
    "updatePullRequest",
    "updatePullRequestReview",
    "updatePullRequestReviewComment",
];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphqlRequest {
    query: String,
    #[serde(default)]
    #[allow(dead_code)]
    variables: Option<serde_json::Value>,
    #[serde(default, rename = "operationName")]
    #[allow(dead_code)]
    operation_name: Option<serde_json::Value>,
}

/// Allow queries, and mutations whose every top-level field is listed.
/// Every mutation in the document is checked, whatever `operationName` picks.
pub(crate) fn graphql_allows(body: &[u8]) -> Result<(), String> {
    let request: GraphqlRequest = serde_json::from_slice(body)
        .map_err(|_| "expected one GraphQL request object with a query".to_string())?;
    for field in mutation_fields(&request.query)? {
        if !GRAPHQL_MUTATIONS.contains(&field.as_str()) {
            return Err(format!("the GraphQL mutation {field} is not allowed"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Punct(u8),
    Spread,
    Name(&'a str),
    /// A string or number literal.
    Value,
}

const UNREADABLE: &str = "could not read this GraphQL document";

fn tokenize(source: &str) -> Result<Vec<Token<'_>>, String> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    let fail = || Err(UNREADABLE.to_string());
    while at < bytes.len() {
        let b = bytes[at];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' | b',' => at += 1,
            0xEF if bytes[at..].starts_with("\u{feff}".as_bytes()) => at += 3,
            b'#' => {
                while at < bytes.len() && !matches!(bytes[at], b'\n' | b'\r') {
                    at += 1;
                }
            }
            b'!' | b'$' | b'&' | b'(' | b')' | b':' | b'=' | b'@' | b'[' | b']' | b'{' | b'}'
            | b'|' => {
                tokens.push(Token::Punct(b));
                at += 1;
            }
            b'.' => {
                if !bytes[at..].starts_with(b"...") {
                    return fail();
                }
                tokens.push(Token::Spread);
                at += 3;
            }
            b'_' | b'a'..=b'z' | b'A'..=b'Z' => {
                let start = at;
                while at < bytes.len() && (bytes[at] == b'_' || bytes[at].is_ascii_alphanumeric()) {
                    at += 1;
                }
                tokens.push(Token::Name(&source[start..at]));
            }
            b'-' | b'0'..=b'9' => {
                at = number_end(bytes, at).ok_or_else(|| UNREADABLE.to_string())?;
                tokens.push(Token::Value);
            }
            b'"' if bytes[at..].starts_with(b"\"\"\"") => {
                at += 3;
                loop {
                    if at >= bytes.len() {
                        return fail();
                    }
                    if bytes[at..].starts_with(b"\\\"\"\"") {
                        at += 4;
                    } else if bytes[at..].starts_with(b"\"\"\"") {
                        at += 3;
                        break;
                    } else {
                        at += 1;
                    }
                }
                tokens.push(Token::Value);
            }
            b'"' => {
                at += 1;
                loop {
                    match bytes.get(at) {
                        None | Some(b'\n' | b'\r') => return fail(),
                        Some(b'"') => {
                            at += 1;
                            break;
                        }
                        Some(b'\\') => match bytes.get(at + 1) {
                            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => at += 2,
                            Some(b'u') => {
                                let hex = bytes
                                    .get(at + 2..at + 6)
                                    .ok_or_else(|| UNREADABLE.to_string())?;
                                if !hex.iter().all(u8::is_ascii_hexdigit) {
                                    return fail();
                                }
                                at += 6;
                            }
                            _ => return fail(),
                        },
                        Some(_) => at += 1,
                    }
                }
                tokens.push(Token::Value);
            }
            _ => return fail(),
        }
    }
    Ok(tokens)
}

/// End of a GraphQL number starting at `at`, or `None` if malformed.
fn number_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    let digits = |at: &mut usize| {
        let start = *at;
        while *at < bytes.len() && bytes[*at].is_ascii_digit() {
            *at += 1;
        }
        *at > start
    };
    if bytes[at] == b'-' {
        at += 1;
    }
    let int_start = at;
    if !digits(&mut at) || (bytes[int_start] == b'0' && at - int_start > 1) {
        return None;
    }
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        if !digits(&mut at) {
            return None;
        }
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        if !digits(&mut at) {
            return None;
        }
    }
    match bytes.get(at) {
        Some(b'.' | b'_' | b'a'..=b'z' | b'A'..=b'Z') => None,
        _ => Some(at),
    }
}

struct Cursor<'a> {
    tokens: Vec<Token<'a>>,
    at: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<Token<'a>> {
        self.tokens.get(self.at).copied()
    }

    fn next(&mut self) -> Option<Token<'a>> {
        let token = self.peek();
        self.at += 1;
        token
    }

    fn eat(&mut self, punct: u8) -> bool {
        if self.peek() == Some(Token::Punct(punct)) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    /// Skip a bracketed group whose opener was just consumed.
    fn skip_group(&mut self) -> Result<(), String> {
        let mut depth = 1;
        while depth > 0 {
            match self.next() {
                None => return Err(UNREADABLE.into()),
                Some(Token::Punct(b'(' | b'[' | b'{')) => depth += 1,
                Some(Token::Punct(b')' | b']' | b'}')) => depth -= 1,
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn skip_directives(&mut self) -> Result<(), String> {
        while self.eat(b'@') {
            let Some(Token::Name(_)) = self.next() else {
                return Err(UNREADABLE.into());
            };
            if self.eat(b'(') {
                self.skip_group()?;
            }
        }
        Ok(())
    }

    /// Skip an operation's optional name, variables and directives, then
    /// consume the `{` that opens its selection set.
    fn operation_header(&mut self) -> Result<(), String> {
        if let Some(Token::Name(_)) = self.peek() {
            self.at += 1;
        }
        if self.eat(b'(') {
            self.skip_group()?;
        }
        self.skip_directives()?;
        if self.eat(b'{') {
            Ok(())
        } else {
            Err(UNREADABLE.into())
        }
    }
}

/// The top-level field names of every mutation in a GraphQL document.
fn mutation_fields(source: &str) -> Result<Vec<String>, String> {
    let mut cursor = Cursor {
        tokens: tokenize(source)?,
        at: 0,
    };
    let mut fields = Vec::new();
    while let Some(token) = cursor.next() {
        match token {
            Token::Punct(b'{') => cursor.skip_group()?,
            Token::Name("query" | "subscription") => {
                cursor.operation_header()?;
                cursor.skip_group()?;
            }
            Token::Name("mutation") => {
                cursor.operation_header()?;
                loop {
                    match cursor.next() {
                        Some(Token::Punct(b'}')) => break,
                        Some(Token::Name(first)) => {
                            let name = if cursor.eat(b':') {
                                match cursor.next() {
                                    Some(Token::Name(name)) => name,
                                    _ => return Err(UNREADABLE.into()),
                                }
                            } else {
                                first
                            };
                            fields.push(name.to_owned());
                            if cursor.eat(b'(') {
                                cursor.skip_group()?;
                            }
                            cursor.skip_directives()?;
                            if cursor.eat(b'{') {
                                cursor.skip_group()?;
                            }
                        }
                        Some(Token::Spread) => {
                            return Err("fragments at the top of a mutation are not allowed".into());
                        }
                        _ => return Err(UNREADABLE.into()),
                    }
                }
            }
            Token::Name("fragment") => {
                let (Some(Token::Name(_)), Some(Token::Name("on")), Some(Token::Name(on))) =
                    (cursor.next(), cursor.next(), cursor.next())
                else {
                    return Err(UNREADABLE.into());
                };
                if on == "Mutation" {
                    return Err("fragments on Mutation are not allowed".into());
                }
                cursor.skip_directives()?;
                if !cursor.eat(b'{') {
                    return Err(UNREADABLE.into());
                }
                cursor.skip_group()?;
            }
            _ => return Err(UNREADABLE.into()),
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z: &str = "0000000000000000000000000000000000000000";
    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    fn rules() -> PushRules {
        PushRules::new(vec!["pithos-clone-*".into(), "feature/exact".into()])
    }

    fn command_list(lines: &[String]) -> Vec<u8> {
        let mut body = Vec::new();
        for line in lines {
            body.extend(pkt(line.as_bytes()));
        }
        body.extend_from_slice(b"0000");
        body
    }

    #[test]
    fn branch_globs_match_a_trailing_star_or_exact_names() {
        let rules = rules();
        assert!(rules.allows_branch("pithos-clone-ab12"));
        assert!(rules.allows_branch("feature/exact"));
        assert!(!rules.allows_branch("pithos-clone-"));
        assert!(!rules.allows_branch("main"));
        assert!(!rules.allows_branch("feature/exact2"));
        assert!(!rules.allows_branch("xpithos-clone-1"));
        assert!(!PushRules::new(vec![]).allows_branch("anything"));
    }

    #[test]
    fn git_routes_allow_only_smart_http() {
        assert_eq!(
            git_route("GET", "/o/r.git/info/refs?service=git-upload-pack"),
            Ok(GitRoute::Advertise)
        );
        assert_eq!(
            git_route("GET", "/o/r/info/refs?service=git-receive-pack"),
            Ok(GitRoute::Advertise)
        );
        assert_eq!(
            git_route("POST", "/o/r.git/git-upload-pack"),
            Ok(GitRoute::UploadPack)
        );
        assert_eq!(
            git_route("POST", "/o/r/git-receive-pack"),
            Ok(GitRoute::ReceivePack)
        );
        for (method, target) in [
            ("GET", "/o/r/info/refs"),
            ("GET", "/o/r/info/refs?service=other"),
            ("POST", "/o/r.git/info/lfs/objects/batch"),
            ("GET", "/o/r/archive/main.zip"),
            ("GET", "/login"),
            ("POST", "/session"),
            ("POST", "/../r/git-receive-pack"),
            ("POST", "/o/r/git-receive-pack?x=1"),
            ("PUT", "/o/r/git-receive-pack"),
            ("GET", "/o/r/git-upload-pack"),
            ("POST", "/o/r/sub/git-receive-pack"),
            ("GET", ".evil.example/o/r/info/refs?service=git-upload-pack"),
            (
                "GET",
                "//evil.example/o/r/info/refs?service=git-upload-pack",
            ),
        ] {
            assert!(git_route(method, target).is_err(), "{method} {target}");
        }
    }

    #[test]
    fn push_commands_parse_until_flush_and_report_capabilities() {
        let mut body = command_list(&[
            format!("{Z} {A} refs/heads/pithos-clone-1\0report-status side-band-64k agent=git/2\n"),
            format!("{A} {B} refs/heads/feature/exact\n"),
        ]);
        body.extend_from_slice(b"PACK....");
        let PushParse::Done {
            commands,
            capabilities,
            consumed,
        } = parse_push_commands(&body)
        else {
            panic!("expected commands");
        };
        assert_eq!(&body[consumed..], b"PACK....");
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].refname, "refs/heads/pithos-clone-1");
        assert_eq!(
            capabilities,
            ["report-status", "side-band-64k", "agent=git/2"]
        );
        assert_eq!(check_push(&rules(), &commands), [None, None]);
        // Every prefix shorter than the flush asks for more input.
        for cut in 0..consumed {
            assert_eq!(
                parse_push_commands(&body[..cut]),
                PushParse::NeedMore,
                "{cut}"
            );
        }
    }

    #[test]
    fn a_bare_flush_probe_has_no_commands() {
        assert_eq!(
            parse_push_commands(b"0000"),
            PushParse::Done {
                commands: vec![],
                capabilities: vec![],
                consumed: 4
            }
        );
    }

    #[test]
    fn deletes_tags_and_other_branches_are_refused() {
        let commands = |line: String| match parse_push_commands(&command_list(&[line])) {
            PushParse::Done { commands, .. } => commands,
            other => panic!("{other:?}"),
        };
        for line in [
            format!("{A} {Z} refs/heads/pithos-clone-1\0report-status"),
            format!("{Z} {A} refs/tags/v1\0report-status"),
            format!("{A} {B} refs/heads/main\0report-status"),
            format!("{A} {B} refs/pull/1/head\0report-status"),
            format!("{A} {B} HEAD\0report-status"),
        ] {
            let verdicts = check_push(&rules(), &commands(line.clone()));
            assert!(verdicts[0].is_some(), "{line}");
        }
    }

    #[test]
    fn malformed_and_signed_pushes_are_invalid() {
        for body in [
            b"zzzz".to_vec(),
            b"0002".to_vec(),
            command_list(&[format!("{A} {B}")]),
            command_list(&[format!("{A} 22 refs/heads/x")]),
            command_list(&[format!("{A} {B}{B} refs/heads/x")]),
            command_list(&["push-cert\0report-status\n".into()]),
            command_list(&[
                format!("{A} {B} refs/heads/a\n"),
                format!("{A} {B} refs/heads/b\0caps\n"),
            ]),
        ] {
            assert!(
                matches!(parse_push_commands(&body), PushParse::Invalid(_)),
                "{body:?}"
            );
        }
    }

    #[test]
    fn rejections_use_report_status_inside_the_sideband() {
        let commands = vec![PushCommand {
            old: A.into(),
            new: B.into(),
            refname: "refs/heads/main".into(),
        }];
        let verdicts = check_push(&rules(), &commands);
        let caps = |list: &[&str]| list.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        assert_eq!(
            push_rejection(&caps(&["side-band-64k"]), &commands, &verdicts),
            None
        );
        let plain = push_rejection(&caps(&["report-status"]), &commands, &verdicts).unwrap();
        let text = String::from_utf8(plain.clone()).unwrap();
        assert!(text.starts_with("000eunpack ok\n"));
        assert!(text.contains(
            "ng refs/heads/main pithos: only these branches can be pushed: pithos-clone-*, feature/exact\n"
        ));
        assert!(text.ends_with("0000"));
        let banded = push_rejection(
            &caps(&["report-status", "side-band-64k"]),
            &commands,
            &verdicts,
        )
        .unwrap();
        assert_eq!(&banded[4..5], &[1]);
        assert_eq!(&banded[5..banded.len() - 4], &plain[..]);
        assert!(banded.ends_with(b"0000"));
    }

    #[test]
    fn rejections_too_long_for_one_packet_fall_back_to_an_http_error() {
        let commands = vec![PushCommand {
            old: A.into(),
            new: B.into(),
            refname: format!("refs/heads/{}", "x".repeat(65_520)),
        }];
        let verdicts = check_push(&rules(), &commands);
        assert!(verdicts[0].is_some());
        assert_eq!(
            push_rejection(&["report-status".to_string()], &commands, &verdicts),
            None
        );
    }

    #[test]
    fn rest_reads_pass_and_writes_follow_the_list() {
        for target in [
            "/repos/o/r/pulls/1/merge",
            "/user",
            "/repos/o/r/contents/x?ref=main",
        ] {
            assert_eq!(api_route("GET", target), Ok(ApiRoute::Pass));
            assert_eq!(api_route("HEAD", target), Ok(ApiRoute::Pass));
        }
        assert_eq!(api_route("POST", "/graphql"), Ok(ApiRoute::Graphql));
        for (method, target) in [
            ("POST", "/repos/o/r/pulls"),
            ("PATCH", "/repos/o/r/pulls/12"),
            ("POST", "/repos/o/r/pulls/12/reviews"),
            ("POST", "/repos/o/r/pulls/12/requested_reviewers"),
            ("POST", "/repos/o/r/issues/3/comments"),
            ("DELETE", "/repos/o/r/issues/3/labels/bug"),
            ("PATCH", "/repos/o/r/issues/comments/99"),
        ] {
            assert_eq!(
                api_route(method, target),
                Ok(ApiRoute::Pass),
                "{method} {target}"
            );
        }
        for (method, target) in [
            ("PUT", "/repos/o/r/pulls/12/merge"),
            ("PUT", "/repos/o/r/pulls/12/update-branch"),
            ("POST", "/repos/o/r/merges"),
            ("PUT", "/repos/o/r/contents/x"),
            ("POST", "/repos/o/r/git/refs"),
            ("PATCH", "/repos/o/r/git/refs/heads/main"),
            ("DELETE", "/repos/o/r/git/refs/heads/x"),
            ("PATCH", "/repos/o/r"),
            ("DELETE", "/repos/o/r"),
            ("POST", "/repos/o/r/hooks"),
            ("POST", "/repos/o/r/keys"),
            ("PUT", "/repos/o/r/actions/secrets/X"),
            ("POST", "/repos/o/r/actions/workflows/1/dispatches"),
            ("POST", "/repos/o/r/rulesets"),
            ("PUT", "/repos/o/r/branches/main/protection"),
            ("POST", "/user/repos"),
            ("POST", "/repos/o/r/forks"),
            ("PATCH", "/repos/o/r/pulls/12x"),
            ("POST", "/repos/o/r/pulls/"),
            ("POST", "/repos/o/r/pulls/../merges"),
            ("POST", "/repos/o/r/%70ulls"),
            ("POST", "//repos/o/r/pulls"),
            ("POST", "/graphql/"),
            ("POST", "/graphql?query=mutation{mergePullRequest}"),
            ("GET", ".attacker.example/steal"),
            ("GET", "@attacker.example/steal"),
            ("HEAD", "//attacker.example/steal"),
            ("GET", "/user#x"),
            ("GET", "*"),
        ] {
            assert!(api_route(method, target).is_err(), "{method} {target}");
        }
    }

    fn graphql(query: &str) -> Result<(), String> {
        graphql_allows(
            serde_json::json!({ "query": query, "variables": {} })
                .to_string()
                .as_bytes(),
        )
    }

    #[test]
    fn graphql_queries_and_listed_mutations_pass() {
        assert!(graphql("query PullRequestForBranch($owner: String!) { repository(owner: $owner, name: \"x\") { id } }").is_ok());
        assert!(graphql("{ viewer { login } }").is_ok());
        assert!(graphql("mutation PullRequestCreate($input: CreatePullRequestInput!) { createPullRequest(input: $input) { pullRequest { id url } } }").is_ok());
        assert!(graphql("mutation { a: addComment(input: {subjectId: \"x\", body: \"} mergePullRequest {\"}) { clientMutationId } b: requestReviews(input: {}) { clientMutationId } }").is_ok());
        assert!(graphql("mutation M($i: X = {a: [1, 2.5e3, -0]}) @dir(x: 1) { closePullRequest(input: $i) @include(if: true) { clientMutationId } }").is_ok());
        assert!(
            graphql("# mergePullRequest\nmutation { createIssue(input: {}) { issue { id } } }")
                .is_ok()
        );
        assert!(graphql("mutation { updatePullRequest(input: {body: \"\"\"has \\\"\"\" and } braces\"\"\"}) { clientMutationId } }").is_ok());
        assert!(
            graphql("fragment F on PullRequest { id } query { node(id: \"x\") { ...F } }").is_ok()
        );
    }

    #[test]
    fn graphql_denies_unlisted_or_hidden_mutations() {
        for query in [
            "mutation { mergePullRequest(input: {}) { clientMutationId } }",
            "mutation { ok: addComment(input: {}) { id } merge: mergePullRequest(input: {}) { id } }",
            "mutation { addComment(input: {}) { id } } mutation Two { updateRef(input: {}) { ref { id } } }",
            "query { viewer { login } } mutation { createCommitOnBranch(input: {}) { commit { oid } } }",
            "mutation { enablePullRequestAutoMerge(input: {}) { clientMutationId } }",
            "mutation { updatePullRequestBranch(input: {}) { clientMutationId } }",
            "mutation { deleteRef(input: {}) { clientMutationId } }",
            "mutation { updateRepository(input: {}) { clientMutationId } }",
            "mutation { ...M }",
            "mutation { ... on Mutation { mergePullRequest(input: {}) { clientMutationId } } }",
            "fragment M on Mutation { mergePullRequest(input: {}) { clientMutationId } }",
            "mutation { addComment(input: {body: \"unterminated }) { id } }",
            "mutation { addComment(input: {body: \"line\nbreak\"}) { id } }",
            "mutation { addComment(input: {n: 01}) { id } }",
            "mutation { addComment(input: {n: 1x}) { id } } mergePullRequest",
            "subscription { x } ; mutation { mergePullRequest { id } }",
            "mutation { addComment(input: {}) { id }",
            "mutation { addComment(input: {s: \"\\q\"}) { id } }",
        ] {
            assert!(graphql(query).is_err(), "{query}");
        }
    }

    #[test]
    fn graphql_envelopes_must_be_one_plain_object() {
        for body in [
            r#"[{"query": "{ viewer { login } }"}]"#,
            r#"{"variables": {}}"#,
            r#"{"query": "{ viewer { login } }", "extensions": {}}"#,
            r#"{"query": "{ viewer { login } }", "query": "mutation { mergePullRequest { id } }"}"#,
            "not json",
        ] {
            assert!(graphql_allows(body.as_bytes()).is_err(), "{body}");
        }
        assert!(
            graphql_allows(br#"{"query": "{ viewer { login } }", "operationName": null}"#).is_ok()
        );
    }
}
