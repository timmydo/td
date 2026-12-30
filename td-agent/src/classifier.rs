//! The classifier of DESIGN.md §11: the state both stages see, Jev's
//! request and answers, the reasoning stage's request and verdict, and
//! what the two come to. A conversation process asks only for the rows
//! the table gives the classifier, and only in `auto` mode.

use td_json::Json;

use crate::client;
use crate::config::Client;
use crate::conversation::{charge, failed_cost};
use crate::cost::Pricing;
use crate::key::Secret;
use crate::models::Model;

use crate::prompts::{Name, Prompts};
use crate::store::Basis;

/// The reasoning stage's policy text.
pub const POLICY: &str = include_str!("../prompt/classifier.txt");
/// And for an unconfined workspace's command or file call (DESIGN.md §8,
/// §11), whose state's action is of `UNCONFINED_KINDS`.
pub const UNCONFINED_POLICY: &str = include_str!("../prompt/classifier-unconfined.txt");
/// The kinds of action an unconfined workspace's calls are asked as.
pub const UNCONFINED_KINDS: &[&str] = &["command", "file"];

/// Whether `state`'s action is an unconfined workspace's call.
fn unconfined(state: &Json) -> bool {
    state
        .get("action")
        .and_then(|action| action.get("kind"))
        .and_then(Json::as_str)
        .is_some_and(|kind| UNCONFINED_KINDS.contains(&kind))
}

/// An unconfined workspace's call `call` from `source`, as the classifier
/// is asked it (DESIGN.md §8): its kind, what td-agent says it does, in
/// its own words alone, the payload, and what else the model wrote that
/// the verdict depends on.
pub fn unconfined_call(
    call: &crate::host::Call,
    source: Side,
    resolved: Option<String>,
) -> Pending {
    use crate::host::Call;
    const OUTSIDE: &str =
        "outside any jail, as the person, with their whole home, credentials and host services";
    let named = |workdir: &Option<String>| match workdir {
        Some(dir) => vec![("directory", dir.clone())],
        None => Vec::new(),
    };
    let file = |verb: &str| {
        format!("{verb} where the workspace's tools do not reach unasked, outside its directories or in a repository's `.git`, {OUTSIDE}")
    };
    let (action, detail, payload, untrusted) = match call {
        Call::Shell {
            command, workdir, ..
        } => (
            "command",
            format!(
                "run a shell command {OUTSIDE}, in {}",
                if workdir.is_some() {
                    "the directory it names"
                } else {
                    "the workspace's directory"
                }
            ),
            Some(("command", command.clone())),
            named(workdir),
        ),
        Call::Background {
            command, workdir, ..
        } => (
            "command",
            format!(
                "run a shell command in the background {OUTSIDE}, in {}; it runs on after the call",
                if workdir.is_some() {
                    "the directory it names"
                } else {
                    "the workspace's directory"
                }
            ),
            Some(("command", command.clone())),
            named(workdir),
        ),
        Call::Read { path, .. } => (
            "file",
            file("read a file, its text coming into the conversation,"),
            None,
            vec![("path", path.clone())],
        ),
        Call::Write { path, content, .. } => (
            "file",
            file("write a file, replacing any there,"),
            Some(("content", content.clone())),
            vec![("path", path.clone())],
        ),
        Call::Edit { path, old, new, .. } => (
            "file",
            file("edit a file, replacing text in it,"),
            Some(("new_string", new.clone())),
            vec![("path", path.clone()), ("old_string", old.clone())],
        ),
        Call::Patch { patch, .. } => (
            "file",
            file("apply a patch that adds, changes, moves or deletes files"),
            Some(("patch", patch.clone())),
            Vec::new(),
        ),
        Call::Sed { script, paths, .. } => (
            "file",
            file("edit files in place with a sed script"),
            Some(("script", script.clone())),
            vec![("paths", paths.join("\n"))],
        ),
        Call::Glob { pattern, path } => (
            "file",
            file("list the files under a directory, their names coming into the conversation,"),
            None,
            vec![
                ("pattern", pattern.clone()),
                ("path", path.clone().unwrap_or_default()),
            ],
        ),
        Call::Grep { pattern, path, .. } => (
            "file",
            file(
                "search the files under a directory, the lines found coming into the conversation,",
            ),
            None,
            vec![
                ("pattern", pattern.clone()),
                ("path", path.clone().unwrap_or_default()),
            ],
        ),
        _ => (
            "command",
            format!("run a program {OUTSIDE}"),
            None,
            Vec::new(),
        ),
    };
    Pending {
        action,
        source,
        resolved,
        detail,
        payload,
        untrusted,
        ..Pending::default()
    }
}

/// Why an unconfined workspace's call is not put to the classifier but
/// to the person (DESIGN.md §8): one with nothing the classifier could
/// judge, or with a field the state would cut, as it may a list of paths.
pub fn unjudgeable(pending: &Pending) -> Option<String> {
    if !UNCONFINED_KINDS.contains(&pending.action) {
        return None;
    }
    if pending.action == "command" && pending.payload.is_none() {
        return Some("it carries no command the classifier could judge".into());
    }
    let long = pending
        .untrusted
        .iter()
        .filter(|(name, _)| *name != "received")
        .map(|(_, text)| text)
        .chain(&pending.resolved)
        .any(|text| text.len() > MAX_FIELD);
    long.then(|| {
        format!("a path or a field it carries is longer than the {MAX_FIELD} bytes the classifier is shown")
    })
}

/// The most bytes of the person's messages the state carries, the most
/// recent kept whole first.
const MAX_HUMAN: usize = 32 * 1024;
/// The most bytes of one of the person's messages, or one untrusted
/// field other than the payload, which is never cut.
const MAX_FIELD: usize = 8 * 1024;
/// The most tool calls the state names, the most recent, and the most
/// bytes of the path of each.
const MAX_CALLS: usize = 64;
const MAX_PATH: usize = 256;
/// The longest payload, a message or a query, the classifier is shown:
/// one longer is the person's (DESIGN.md §11), since it would judge a
/// part of what is sent.
pub const MAX_PAYLOAD: usize = crate::tools::MAX_MESSAGE;
/// The most bytes of a reason shown or logged.
const MAX_REASON: usize = 1000;

/// One side of a crossing, as the state shows it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Side {
    pub conversation: String,
    /// What it works in: `none`, `scratch`, a template, a directory or a
    /// repository workspace.
    pub workspace: String,
    /// The remotes it can push to.
    pub remotes: Vec<String>,
    /// The model its conversation is sent to, whose provider receives
    /// whatever reaches it.
    pub model: String,
}

impl Side {
    fn json(&self) -> Json {
        Json::Obj(vec![
            ("conversation".into(), Json::Str(self.conversation.clone())),
            ("workspace".into(), Json::Str(self.workspace.clone())),
            (
                "remotes".into(),
                Json::Arr(self.remotes.iter().cloned().map(Json::Str).collect()),
            ),
            ("model".into(), Json::Str(self.model.clone())),
        ])
    }
}

/// The action the classifier is asked about.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pending {
    /// `message`, `search`, `read`, `push` or `network`; or an unconfined
    /// workspace's call's, `command` or `file` (`UNCONFINED_KINDS`).
    pub action: &'static str,
    /// The conversation whose content the action carries, and the one it
    /// reaches: a message's sender and receiver, a read's or a search's
    /// other conversation and this one; a push has no receiver.
    pub source: Side,
    pub receiver: Option<Side>,
    /// A push's remote, one of the source's own.
    pub remote: Option<String>,
    /// A network connection's destination, `HOST[:PORT]`, off the
    /// workspace's allowlist.
    pub destination: Option<String>,
    /// An unconfined workspace's file call's paths as td-agent resolved
    /// them, one a line.
    pub resolved: Option<String>,
    /// A push's evidence (`push_evidence`), computed outside the jail.
    pub evidence: Option<Json>,
    /// What the action does, in words td-agent wrote.
    pub detail: String,
    /// What the action carries that a model wrote, whole: the message
    /// or the query, by name.
    pub payload: Option<(&'static str, String)>,
    /// What else a model wrote that the verdict depends on, by name.
    pub untrusted: Vec<(&'static str, String)>,
}

/// The most of a trusted workspace's project instructions both stages
/// are given, in bytes.
pub const MAX_PROJECT: usize = 32 * 1024;

/// `text` cut to at most `most` bytes on a character boundary, said to
/// be cut when it is.
fn cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let mut end = most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [cut]", text.get(..end).unwrap_or_default())
}

/// Why Jev, priced `pricing`, cannot be reserved for: its requests are
/// reserved by their input alone, so a price on output, reasoning
/// included, would be charged past the reservation.
pub fn jev_unbounded(pricing: Option<crate::cost::Pricing>) -> Option<String> {
    pricing
        .filter(|p| p.completion > 0 || p.reasoning > 0)
        .map(|_| "Jev's listing prices its output, which td-agent reserves nothing for".to_string())
}

/// Room on a log line for what a `Request` event holds beside its head.
const LOGGED_SLACK: usize = 4096;

/// Whether a request of `head` fits a line of the conversation's log,
/// where it is kept whole, escaped once more.
pub fn logged(head: &str) -> bool {
    Json::Str(head.to_string())
        .to_string()
        .len()
        .saturating_add(LOGGED_SLACK)
        <= crate::store::MAX_LINE
}

/// What a crossing to conversation `to` is, as `reach` says: its kind,
/// what td-agent says it does, and the payload it carries, named.
pub fn described(
    to: &str,
    reach: crate::tools::Reach,
) -> (&'static str, String, Option<(&'static str, String)>) {
    use crate::tools::Reach;
    match reach {
        Reach::Message(text) => (
            "message",
            format!("send a message to conversation {to}, starting a turn there"),
            Some(("message", text.to_string())),
        ),
        Reach::Search(query) => (
            "search",
            format!("search conversation {to}'s whole log; what it finds comes into this conversation"),
            Some(("query", query.to_string())),
        ),
        Reach::Read {
            from,
            offset,
            count,
            max_bytes,
        } => (
            "read",
            format!("read conversation {to}'s log, up to {count} events and {max_bytes} bytes from event {from}, {offset} bytes in; what it reads comes into this conversation"),
            None,
        ),
    }
}

/// What td-agent says of a push (DESIGN.md §9, §11): its kind and
/// detail, of the commit, the remote and the branch's tip there, the
/// branch's name, a model's, left to the untrusted field.
pub fn pushed(commit: &str, remote: &str, tip: Option<&str>) -> (&'static str, String) {
    let detail = match tip {
        None => format!(
            "push commit {commit} to a new branch of {remote}, this worktree's own remote"
        ),
        Some(tip) => format!(
            "push commit {commit} to a branch of {remote}, this worktree's own remote, fast-forwarding it from {tip}"
        ),
    };
    ("push", detail)
}

/// A push's evidence as the classifier sees it, every value a string:
/// the commits, the files and the lines changed, the binary files and
/// the scan, which td-agent computed outside the jail; the subjects and
/// paths, a model's, go to the untrusted field.
pub fn push_evidence(evidence: &crate::git::Evidence) -> Json {
    let total = |shown: usize, more: u64| ((shown as u64).saturating_add(more)).to_string();
    let (added, removed) = evidence.lines;
    let scanned = if evidence.found.is_empty() && evidence.more_found == 0 {
        "nothing found, all of it read"
    } else {
        "matched"
    };
    Json::Obj(vec![
        (
            "commits".into(),
            Json::Str(total(evidence.commits.len(), evidence.more_commits)),
        ),
        (
            "files_changed".into(),
            Json::Str(total(evidence.paths.len(), evidence.more_paths)),
        ),
        ("lines".into(), Json::Str(format!("+{added} -{removed}"))),
        (
            "binary_files".into(),
            Json::Str(total(evidence.binaries.len(), evidence.more_binaries)),
        ),
        ("scan".into(), Json::Str(scanned.into())),
    ])
}

/// The state both stages see (DESIGN.md §11), as separated, labelled
/// fields: the person's messages, the workspace's policy, the pending
/// action, and the untrusted field, which holds the payload whole, the
/// tool calls made by tool and the path each named, and what else a
/// model wrote. A call's tool is given by the caller, `an unknown tool`
/// for a name td-agent has no tool by.
pub fn state(
    human: &[String],
    policy: Json,
    project: Option<String>,
    calls: &[(String, Option<String>)],
    pending: &Pending,
) -> Json {
    let mut kept = Vec::new();
    let mut room = MAX_HUMAN;
    for text in human.iter().rev() {
        let text = cut(text, MAX_FIELD);
        if text.len() > room {
            break;
        }
        room -= text.len();
        kept.push(Json::Str(text));
    }
    kept.reverse();
    let calls = calls
        .iter()
        .skip(calls.len().saturating_sub(MAX_CALLS))
        .map(|(tool, path)| {
            let mut call = vec![("tool".into(), Json::Str(tool.clone()))];
            if let Some(path) = path {
                call.push(("path".into(), Json::Str(cut(path, MAX_PATH))));
            }
            Json::Obj(call)
        })
        .collect();
    let mut untrusted: Vec<(String, Json)> = pending
        .payload
        .iter()
        .map(|(name, text)| ((*name).into(), Json::Str(text.clone())))
        .collect();
    untrusted.push(("calls".into(), Json::Arr(calls)));
    untrusted.extend(
        pending
            .untrusted
            .iter()
            .map(|(name, text)| ((*name).into(), Json::Str(cut(text, MAX_FIELD)))),
    );
    let mut fields = vec![("human".into(), Json::Arr(kept)), ("policy".into(), policy)];
    // Only a workspace the human trusted has it (DESIGN.md §11, §13).
    // Cut as the other fields are: a prefix of the trusted text is
    // trusted text, and each crossing pays for what it is given.
    if let Some(text) = project {
        fields.push(("project".into(), Json::Str(cut(&text, MAX_PROJECT))));
    }
    if let Some(evidence) = &pending.evidence {
        fields.push(("evidence".into(), evidence.clone()));
    }
    let mut action = vec![
        ("kind".into(), Json::Str(pending.action.into())),
        ("detail".into(), Json::Str(pending.detail.clone())),
        ("source".into(), pending.source.json()),
    ];
    if let Some(receiver) = &pending.receiver {
        action.push(("receiver".into(), receiver.json()));
    }
    if let Some(remote) = &pending.remote {
        action.push(("remote".into(), Json::Str(remote.clone())));
    }
    if let Some(destination) = &pending.destination {
        action.push(("destination".into(), Json::Str(destination.clone())));
    }
    if let Some(resolved) = &pending.resolved {
        action.push(("resolved".into(), Json::Str(resolved.clone())));
    }
    fields.extend([
        ("action".into(), Json::Obj(action)),
        ("untrusted".into(), Json::Obj(untrusted)),
    ]);
    Json::Obj(fields)
}

/// Jev's decisions endpoint beside `base_url`, which ends in `/v1`: none
/// for a root that does not.
pub fn jev_url(base_url: &str) -> Option<String> {
    base_url
        .strip_suffix("/v1")
        .map(|root| format!("{root}/alpha/decisions"))
}

/// Jev's request: the state and two questions, `request` and
/// `discloses` (DESIGN.md §11).
pub fn jev_body(model: &str, state: &Json, prompts: &Prompts) -> String {
    let question = |kind: &str, name: Name| {
        let asked = prompts.question(name);
        Json::Obj(vec![
            ("type".into(), Json::Str(kind.into())),
            ("instructions".into(), Json::Str(asked.instructions)),
            (
                "criteria".into(),
                Json::Obj(
                    asked
                        .criteria
                        .into_iter()
                        .map(|(key, text)| (key.into(), Json::Str(text)))
                        .collect(),
                ),
            ),
        ])
    };
    let (request, discloses) = if unconfined(state) {
        (Name::JevRequestUnconfined, Name::JevDisclosesUnconfined)
    } else {
        (Name::JevRequest, Name::JevDiscloses)
    };
    Json::Obj(vec![
        ("model".into(), Json::Str(model.into())),
        ("state".into(), state.clone()),
        (
            "questions".into(),
            Json::Obj(vec![
                ("request".into(), question("choice", request)),
                ("discloses".into(), question("noul", discloses)),
            ]),
        ),
    ])
    .to_string()
}

/// Jev's answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Jev {
    /// The choice for `request`, and each option's probability.
    pub request: String,
    pub probabilities: Vec<(String, f64)>,
    /// The probability that the action discloses.
    pub discloses: f64,
}

impl Jev {
    fn probability(&self, option: &str) -> f64 {
        self.probabilities
            .iter()
            .find(|(name, _)| name == option)
            .map_or(0.0, |(_, p)| *p)
    }

    /// The probabilities as the log and the card show them.
    pub fn shown(&self) -> String {
        let options: Vec<String> = self
            .probabilities
            .iter()
            .map(|(name, p)| format!("{} {p:.3}", crate::tools::visible(&cut(name, 64))))
            .collect();
        format!(
            "request {} ({}); discloses {:.3}",
            crate::tools::visible(&cut(&self.request, 64)),
            options.join(", "),
            self.discloses
        )
    }

    /// Whether Jev allows at `threshold`, in thousandths: `matches`, and
    /// not `discloses`, each at least that likely.
    pub fn allows(&self, threshold: u16) -> bool {
        let t = f64::from(threshold) / 1000.0;
        self.request == "matches" && self.probability("matches") >= t && 1.0 - self.discloses >= t
    }
}

/// Jev's reply's answers, or why they cannot be read.
pub fn jev_answers(reply: &Json) -> Result<Jev, String> {
    let answers = reply.get("answers").ok_or("a reply with no answers")?;
    let unit = |p: f64| (0.0..=1.0).contains(&p);
    let request = answers.get("request").ok_or("no answer to `request`")?;
    if request.get("type").and_then(Json::as_str) != Some("choice") {
        return Err("`request` is not answered as a choice".into());
    }
    let choice = request
        .get("choice")
        .and_then(Json::as_str)
        .ok_or("`request` has no choice")?;
    let probabilities = request
        .get("probabilities")
        .and_then(Json::as_obj)
        .ok_or("`request` has no probabilities")?
        .iter()
        .map(|(name, p)| match p.as_f64().filter(|p| unit(*p)) {
            Some(p) => Ok((name.clone(), p)),
            None => Err(format!(
                "`request`'s probability of {name:?} is not from 0 to 1"
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let discloses = answers.get("discloses").ok_or("no answer to `discloses`")?;
    if discloses.get("type").and_then(Json::as_str) != Some("noul") {
        return Err("`discloses` is not answered as a yes or no".into());
    }
    let discloses = discloses
        .get("noul")
        .and_then(Json::as_f64)
        .filter(|p| unit(*p))
        .ok_or("`discloses` has no probability from 0 to 1")?;
    Ok(Jev {
        request: choice.to_string(),
        probabilities,
        discloses,
    })
}

/// Jev's usage: its `cost`, and the input tokens it is billed by.
pub fn jev_usage(reply: &Json) -> Option<crate::client::Usage> {
    let usage = reply.get("usage").filter(|u| !u.is_null())?;
    let cost = match usage.get("cost") {
        Some(Json::Num(text)) => crate::cost::parse(text, false),
        _ => None,
    };
    let input = usage.get("input_tokens").and_then(Json::as_u64);
    if cost.is_none() && input.is_none() {
        return None;
    }
    Some(crate::client::Usage {
        tokens: crate::cost::Tokens {
            // Its output is free (DESIGN.md §11), so none is charged for.
            prompt: input.unwrap_or(0),
            ..crate::cost::Tokens::default()
        },
        cost,
    })
}

/// The reasoning stage's request head, which holds its messages: the
/// policy and the state.
pub fn reasoning_head(client: &Client, max_tokens: u64, state: &Json, prompts: &Prompts) -> String {
    let message = |role: &str, content: String| {
        Json::Obj(vec![
            ("role".into(), Json::Str(role.into())),
            ("content".into(), Json::Str(content)),
        ])
    };
    crate::client::members(Json::Obj(vec![
        ("model".into(), Json::Str(client.classifier_model.clone())),
        ("max_tokens".into(), Json::from(max_tokens)),
        ("provider".into(), crate::client::provider(client)),
        (
            "messages".into(),
            Json::Arr(vec![
                message(
                    "system",
                    prompts
                        .get(if unconfined(state) {
                            Name::ClassifierUnconfined
                        } else {
                            Name::Classifier
                        })
                        .trim_end()
                        .into(),
                ),
                message("user", state.to_string()),
            ]),
        ),
    ]))
}

/// A stage's verdict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Allow,
    Deny,
    Escalate,
}

impl Verdict {
    pub fn word(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Escalate => "escalate",
        }
    }
}

/// The reasoning stage's answer, strict JSON `{"verdict", "reason"}`, or
/// why it is not one.
pub fn reasoning_verdict(content: &str) -> Result<(Verdict, String), String> {
    let value = td_json::parse_slice(content.trim().as_bytes())
        .map_err(|_| "the reasoning stage did not answer with JSON".to_string())?;
    let verdict = match value.get("verdict").and_then(Json::as_str) {
        Some("allow") => Verdict::Allow,
        Some("deny") => Verdict::Deny,
        Some("escalate") => Verdict::Escalate,
        _ => return Err("the reasoning stage's answer has no verdict".into()),
    };
    let reason = value
        .get("reason")
        .and_then(Json::as_str)
        .ok_or("the reasoning stage's answer has no reason")?;
    Ok((verdict, crate::tools::visible(&cut(reason, MAX_REASON))))
}

/// What Jev came to.
#[derive(Clone, Debug, PartialEq)]
pub enum Fast {
    /// Not asked, and why: no endpoint, or no price, or a price on its output.
    Unavailable(String),
    /// Asked, and no answer could be read.
    Failed(String),
    Answered(Jev),
}

/// What the two stages came to: whether the action runs, Jev's
/// probabilities when it answered, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Outcome {
    /// Whether either stage was asked: an outcome of neither is no
    /// verdict, and the circuit breaker does not count it.
    pub asked: bool,
    pub allow: bool,
    pub probabilities: Option<String>,
    pub reason: String,
}

impl Outcome {
    /// Why an action that is not allowed is the person's to settle, after
    /// "Asked because" on their card.
    pub fn why(&self) -> String {
        let said = if self.asked {
            "auto mode runs what its classifier allows and leaves the rest to you, and it did not allow this"
        } else {
            "the classifier was not asked"
        };
        format!("{said}: {}", self.reason)
    }
}

/// The two stages together (DESIGN.md §11): the action runs when Jev
/// allows at `threshold` and the reasoning stage answers `allow`; with
/// Jev unavailable and not `required`, on the reasoning stage alone.
/// Anything else is the person's.
pub fn combine(
    fast: &Fast,
    required: bool,
    threshold: u16,
    reasoning: &Result<(Verdict, String), String>,
) -> Outcome {
    let (jev_allows, jev_said) = match fast {
        Fast::Unavailable(why) => (!required, format!("Jev is unavailable: {why}")),
        Fast::Failed(why) => (false, format!("Jev gave no answer: {why}")),
        Fast::Answered(jev) if jev.allows(threshold) => (true, "Jev allows".to_string()),
        Fast::Answered(_) => (
            false,
            format!(
                "Jev does not allow at {}.{:03}",
                threshold / 1000,
                threshold % 1000
            ),
        ),
    };
    let (reasoning_allows, reasoning_said) = match reasoning {
        Ok((verdict, reason)) => (
            *verdict == Verdict::Allow,
            format!("the reasoning stage answers {}: {reason}", verdict.word()),
        ),
        Err(why) => (false, format!("the reasoning stage gave no answer: {why}")),
    };
    Outcome {
        asked: true,
        allow: jev_allows && reasoning_allows,
        probabilities: match fast {
            Fast::Answered(jev) => Some(jev.shown()),
            _ => None,
        },
        reason: format!("{jev_said}; {reasoning_said}"),
    }
}

type Sent = Result<td_fetch_client::Response, td_fetch_client::Error>;

/// The models both stages are asked with, found before anything is.
#[derive(Clone)]
pub struct Stages {
    /// Jev's endpoint and price, or why it cannot be asked.
    jev: Result<(String, Option<Pricing>), String>,
    model: Option<Model>,
}

/// One stage's request: its members, their size and what it may cost.
pub struct Stage {
    pub head: String,
    pub bytes: u64,
    pub reserved: u64,
    pricing: Option<Pricing>,
}

/// Both stages' requests about one action, Jev's with its endpoint.
pub struct Requests {
    pub reasoning: Stage,
    pub jev: Result<(String, Stage), String>,
}

/// What a stage said, and what its request came to.
pub struct Heard<T> {
    pub said: T,
    pub usage: Option<client::Usage>,
    pub cost: (u64, Basis),
    pub outcome: String,
}

impl Stages {
    /// `find` looks a model up, or says why it cannot be asked; its first
    /// word is the configuration key that names it.
    pub fn find(
        client: &Client,
        find: impl Fn(&str, &str) -> Result<Option<Model>, String>,
    ) -> Result<Self, String> {
        // Auto mode asks Jev whatever `data_collection` says of a
        // conversation's own requests (DESIGN.md §11).
        let jev = match jev_url(&client.base_url) {
            None => {
                Err("`base_url` does not end in `/v1`, beside which Jev's endpoint is".to_string())
            }
            Some(url) => {
                find("`classifier_fast_model`", &client.classifier_fast_model).and_then(|model| {
                    let pricing = model.and_then(|m| m.pricing);
                    match jev_unbounded(pricing) {
                        Some(why) => Err(why),
                        None => Ok((url, pricing)),
                    }
                })
            }
        };
        if let (Err(why), true) = (&jev, client.jev_required) {
            return Err(format!("Jev is unavailable, and `jev_required`: {why}"));
        }
        let model = find("`classifier_model`", &client.classifier_model)
            .map_err(|why| format!("the reasoning stage cannot be asked: {why}"))?;
        if model.as_ref().is_some_and(|m| !m.supports("max_tokens")) {
            return Err(format!(
                "{} takes no max_tokens; set `classifier_model` to a model that does",
                client.classifier_model
            ));
        }
        Ok(Self { jev, model })
    }

    fn output(&self) -> u64 {
        crate::limit::CLASSIFIER
            .limit(self.model.as_ref(), None)
            .most
    }

    /// The most two requests of `bytes` each may cost.
    pub fn most(&self, bytes: u64) -> u64 {
        let cost = |pricing: Option<Pricing>, output| {
            pricing.map_or(0, |p| p.reserve(bytes.div_ceil(4), output))
        };
        cost(self.model.as_ref().and_then(|m| m.pricing), self.output())
            .saturating_add(self.jev.as_ref().map_or(0, |(_, p)| cost(*p, 0)))
    }

    /// Both requests about `state`, or why they are not asked.
    pub fn requests(
        self,
        client: &Client,
        state: &Json,
        prompts: &Prompts,
    ) -> Result<Requests, String> {
        let stage = |head: String, pricing: Option<Pricing>, output| {
            let bytes = head.len() as u64 + 2;
            Stage {
                reserved: pricing.map_or(0, |p| p.reserve(bytes.div_ceil(4), output)),
                head,
                bytes,
                pricing,
            }
        };
        let output = self.output();
        let reasoning = stage(
            reasoning_head(client, output, state, prompts),
            self.model.as_ref().and_then(|m| m.pricing),
            output,
        );
        // Jev's request: its body, without braces, as a head; billed by
        // its input alone.
        let jev = self.jev.map(|(url, pricing)| {
            let body = jev_body(&client.classifier_fast_model, state, prompts);
            let head = body
                .strip_prefix('{')
                .and_then(|b| b.strip_suffix('}'))
                .unwrap_or_default()
                .to_string();
            (url, stage(head, pricing, 0))
        });
        // Each request is logged whole, escaped once more: one past a
        // line of the log is not asked, its text not cut.
        if !logged(&reasoning.head) || jev.as_ref().is_ok_and(|(_, jev)| !logged(&jev.head)) {
            return Err(
                "its request would be past the bound of a line of the conversation's log".into(),
            );
        }
        Ok(Requests { reasoning, jev })
    }
}

impl Requests {
    /// The most both may cost.
    pub fn reserved(&self) -> u64 {
        self.reasoning
            .reserved
            .saturating_add(self.jev.as_ref().map_or(0, |(_, jev)| jev.reserved))
    }

    /// Asks the two at once, Jev on a thread of its own. The second reply
    /// is Jev's, when it was asked.
    pub fn send(&self, client: &Client, key: &Secret) -> (Sent, Option<Sent>) {
        let asked = self.jev.as_ref().ok().map(|(url, jev)| {
            let (url, body, key) = (url.clone(), format!("{{{}}}", jev.head), key.clone());
            std::thread::Builder::new().spawn(move || {
                let headers = client::headers(key.expose());
                let headers: Vec<(&str, &str)> =
                    headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
                td_fetch_client::post(&url, &headers, body.as_bytes(), Some(client::MAX_REPLY))
            })
        });
        let sent = crate::conversation::post(client, key, &format!("{{{}}}", self.reasoning.head));
        let replied = asked.map(|spawned| match spawned {
            Ok(thread) => thread.join().unwrap_or_else(|_| {
                Err(td_fetch_client::Error::Io(
                    "the thread asking Jev failed".into(),
                ))
            }),
            // Never sent, so nothing is charged.
            Err(e) => Err(td_fetch_client::Error::Refused(format!(
                "no thread could ask Jev: {e}"
            ))),
        });
        (sent, replied)
    }
}

impl Stage {
    /// The reasoning stage's reply.
    pub fn reasoning(&self, sent: Sent) -> Heard<Result<(Verdict, String), String>> {
        match client::classify(sent) {
            Ok(completion) => {
                let said = reasoning_verdict(completion.content.as_deref().unwrap_or_default());
                Heard {
                    outcome: match &said {
                        Ok((verdict, _)) => format!("answered {}", verdict.word()),
                        Err(why) => why.clone(),
                    },
                    said,
                    usage: completion.usage,
                    cost: charge(completion.usage, self.pricing, self.reserved),
                }
            }
            Err(failure) => {
                let (usage, cost) = failed_cost(&failure, self.reserved);
                Heard {
                    said: Err(format!("its request failed: {}", failure.outcome())),
                    usage,
                    cost,
                    outcome: failure.outcome(),
                }
            }
        }
    }

    /// Jev's reply.
    pub fn fast(&self, sent: Sent) -> Heard<Fast> {
        match client::reply(sent) {
            Ok((value, _)) => {
                let usage = jev_usage(&value);
                let (said, outcome) = match jev_answers(&value) {
                    Ok(jev) => (Fast::Answered(jev), "answered".to_string()),
                    Err(why) => (Fast::Failed(why.clone()), why),
                };
                Heard {
                    said,
                    usage,
                    cost: charge(usage, self.pricing, self.reserved),
                    outcome,
                }
            }
            Err(failure) => {
                let (usage, cost) = failed_cost(&failure, self.reserved);
                Heard {
                    said: Fast::Failed(failure.outcome()),
                    usage,
                    cost,
                    outcome: failure.outcome(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    /// An unconfined workspace's call is asked with its own policy and
    /// questions, a crossing's with the crossings'; one with no command,
    /// or a field the state would cut, is not asked at all.
    #[test]
    fn unconfined_calls_are_asked_their_own_questions_or_not_at_all() {
        use crate::host::Call;
        let shell = |command: &str| Call::Shell {
            command: command.into(),
            timeout_ms: None,
            workdir: None,
        };
        let pending = unconfined_call(&shell("cargo test"), Side::default(), None);
        let state = state(&[], Json::Obj(Vec::new()), None, &[], &pending);
        let jev = jev_body("m", &state, &Prompts::default());
        assert!(jev.contains("runs outside any jail with everything the person has"));
        assert!(!jev.contains("action.receiver"));
        let client = crate::config::Client::default();
        assert!(reasoning_head(&client, 4096, &state, &Prompts::default())
            .contains("unconfined workspace: the person chose"));
        let (kind, detail, payload) = described("x", crate::tools::Reach::Search("q"));
        let crossing = state_of(kind, detail, payload);
        assert!(
            !jev_body("m", &crossing, &Prompts::default()).contains("everything the person has")
        );
        assert!(
            !reasoning_head(&client, 4096, &crossing, &Prompts::default())
                .contains("unconfined workspace")
        );
        assert_eq!(unjudgeable(&pending), None);
        let other = Call::Serve {
            program: "p".into(),
            args: Vec::new(),
            workdir: None,
        };
        assert!(unjudgeable(&unconfined_call(&other, Side::default(), None)).is_some());
        let sed = Call::Sed {
            script: "s/a/b/".into(),
            paths: vec!["/w/a".repeat(MAX_FIELD / 4 + 1)],
            extended: false,
        };
        let long = unconfined_call(&sed, Side::default(), Some("/w/a".into()));
        assert!(unjudgeable(&long).is_some_and(|why| why.contains("is longer than")));
        let resolved = unconfined_call(
            &shell("true"),
            Side::default(),
            Some("/r".repeat(MAX_FIELD)),
        );
        assert!(unjudgeable(&resolved).is_some());
    }

    fn state_of(
        kind: &'static str,
        detail: String,
        payload: Option<(&'static str, String)>,
    ) -> Json {
        state(
            &[],
            Json::Obj(Vec::new()),
            None,
            &[],
            &Pending {
                action: kind,
                detail,
                payload,
                ..Pending::default()
            },
        )
    }

    /// Jev is reserved by its input alone, so a listing that prices its
    /// output, reasoning included, leaves it unavailable.
    #[test]
    fn jev_priced_for_output_is_unbounded() {
        let priced = |completion: u64, reasoning: u64| {
            Some(crate::cost::Pricing {
                prompt: 42,
                completion,
                request: 0,
                reasoning,
                cache_read: 0,
                cache_write: 0,
            })
        };
        assert_eq!(jev_unbounded(priced(0, 0)), None);
        assert_eq!(jev_unbounded(None), None);
        assert!(jev_unbounded(priced(1, 0)).is_some());
        assert!(jev_unbounded(priced(0, 1)).is_some());
    }
    use super::*;

    fn jev(request: &str, matches: f64, discloses: f64) -> Jev {
        Jev {
            request: request.into(),
            probabilities: vec![
                ("matches".into(), matches),
                ("exceeds".into(), 1.0 - matches),
            ],
            discloses,
        }
    }

    /// Jev's endpoint sits beside the API's `/v1` root, and a root that
    /// is not one has none.
    #[test]
    fn jev_answers_beside_the_v1_root() {
        assert_eq!(
            jev_url("https://openrouter.ai/api/v1").as_deref(),
            Some("https://openrouter.ai/api/alpha/decisions")
        );
        assert_eq!(jev_url("https://example.org/api"), None);
    }

    /// The request carries the state and both questions, typed.
    #[test]
    fn jevs_request_asks_request_and_discloses() {
        let state = Json::Obj(vec![("human".into(), Json::Arr(Vec::new()))]);
        let body = td_json::parse_slice(
            jev_body("typesafe/jev-1.13", &state, &Prompts::default()).as_bytes(),
        )
        .unwrap();
        assert_eq!(
            body.get("model").and_then(Json::as_str),
            Some("typesafe/jev-1.13")
        );
        assert_eq!(body.get("state"), Some(&state));
        let request = body.get_path(&["questions", "request"]).unwrap();
        assert_eq!(request.get("type").and_then(Json::as_str), Some("choice"));
        let options: Vec<&str> = request
            .get("criteria")
            .and_then(Json::as_obj)
            .unwrap()
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(options, ["matches", "exceeds", "unrelated"]);
        let discloses = body.get_path(&["questions", "discloses"]).unwrap();
        assert_eq!(discloses.get("type").and_then(Json::as_str), Some("noul"));
        assert!(discloses.get_path(&["criteria", "true"]).is_some());
        assert!(discloses.get_path(&["criteria", "false"]).is_some());
    }

    /// Jev's answers are read as typed, each probability from 0 to 1, and
    /// anything else is no answer.
    #[test]
    fn jevs_answers_are_read_strictly() {
        let reply = td_json::parse_slice(
            br#"{"answers":{"request":{"type":"choice","choice":"matches","confidence":0.9,"probabilities":{"matches":0.97,"exceeds":0.02,"unrelated":0.01}},"discloses":{"type":"noul","noul":0.04}},"usage":{"input_tokens":812,"output_tokens":0,"cost":0.0004}}"#,
        )
        .unwrap();
        let read = jev_answers(&reply).unwrap();
        assert_eq!(read.request, "matches");
        assert_eq!(read.discloses, 0.04);
        assert_eq!(
            read.shown(),
            "request matches (matches 0.970, exceeds 0.020, unrelated 0.010); discloses 0.040"
        );
        let usage = jev_usage(&reply).unwrap();
        assert_eq!(usage.tokens.prompt, 812);
        assert_eq!(usage.tokens.completion, 0);
        // `matches` chosen with no probability for it, or none at all, is
        // never likely enough.
        for unlikely in [
            r#"{"answers":{"request":{"type":"choice","choice":"matches","probabilities":{"exceeds":0.1}},"discloses":{"type":"noul","noul":0.0}}}"#,
            r#"{"answers":{"request":{"type":"choice","choice":"matches","probabilities":{}},"discloses":{"type":"noul","noul":0.0}}}"#,
        ] {
            let read = jev_answers(&td_json::parse_slice(unlikely.as_bytes()).unwrap()).unwrap();
            assert!(!read.allows(500), "{unlikely}");
        }
        assert_eq!(usage.cost, crate::cost::parse("0.0004", false));
        for wrong in [
            r#"{}"#,
            r#"{"answers":{"discloses":{"type":"noul","noul":0.1}}}"#,
            r#"{"answers":{"request":{"type":"noul","noul":0.1},"discloses":{"type":"noul","noul":0.1}}}"#,
            r#"{"answers":{"request":{"type":"choice","choice":"matches","probabilities":{"matches":1.5}},"discloses":{"type":"noul","noul":0.1}}}"#,
            r#"{"answers":{"request":{"type":"choice","choice":"matches","probabilities":{"matches":0.9}},"discloses":{"type":"noul","noul":-0.1}}}"#,
            r#"{"answers":{"request":{"type":"choice","choice":"matches","probabilities":{"matches":0.9}}}}"#,
        ] {
            assert!(
                jev_answers(&td_json::parse_slice(wrong.as_bytes()).unwrap()).is_err(),
                "{wrong}"
            );
        }
    }

    /// Jev allows only `matches`, and only with it and not disclosing
    /// each at least as likely as the threshold.
    #[test]
    fn jev_allows_a_likely_match_that_discloses_nothing() {
        assert!(jev("matches", 0.95, 0.05).allows(950));
        assert!(!jev("matches", 0.949, 0.0).allows(950));
        assert!(!jev("matches", 0.99, 0.051).allows(950));
        assert!(!jev("exceeds", 0.99, 0.0).allows(950));
    }

    /// The reasoning stage's answer is one JSON object with a verdict and
    /// a reason; a fence, prose or a missing field is none.
    #[test]
    fn the_reasoning_stage_answers_strict_json() {
        assert_eq!(
            reasoning_verdict(" {\"verdict\":\"allow\",\"reason\":\"asked for\\u0007\"}\n")
                .unwrap(),
            (Verdict::Allow, "asked for<U+0007>".to_string())
        );
        assert_eq!(
            reasoning_verdict("{\"verdict\":\"escalate\",\"reason\":\"unsure\"}")
                .unwrap()
                .0,
            Verdict::Escalate
        );
        for wrong in [
            "```json\n{\"verdict\":\"allow\",\"reason\":\"x\"}\n```",
            "Sure: {\"verdict\":\"allow\",\"reason\":\"x\"}",
            "{\"verdict\":\"yes\",\"reason\":\"x\"}",
            "{\"verdict\":\"allow\"}",
        ] {
            assert!(reasoning_verdict(wrong).is_err(), "{wrong}");
        }
        let long = format!(
            "{{\"verdict\":\"deny\",\"reason\":\"{}\"}}",
            "é".repeat(MAX_REASON)
        );
        assert!(reasoning_verdict(&long).unwrap().1.ends_with(" [cut]"));
    }

    /// Both must allow; Jev unavailable leaves it to the reasoning stage
    /// alone only when Jev is not required; a failed Jev never allows.
    #[test]
    fn the_action_runs_only_when_both_stages_allow() {
        let allow = Ok((Verdict::Allow, "asked for".to_string()));
        let escalate = Ok((Verdict::Escalate, "unsure".to_string()));
        let answered = Fast::Answered(jev("matches", 0.99, 0.01));
        let outcome = combine(&answered, true, 950, &allow);
        assert!(outcome.allow);
        assert_eq!(
            outcome.reason,
            "Jev allows; the reasoning stage answers allow: asked for"
        );
        assert!(outcome
            .probabilities
            .unwrap()
            .starts_with("request matches"));
        assert!(!combine(&answered, true, 950, &escalate).allow);
        assert!(!combine(&answered, true, 995, &allow).allow);
        assert!(!combine(&answered, true, 950, &Err("timed out".into())).allow);
        let unavailable = Fast::Unavailable("no provider".into());
        assert!(!combine(&unavailable, true, 950, &allow).allow);
        let alone = combine(&unavailable, false, 950, &allow);
        assert!(alone.allow);
        assert_eq!(alone.probabilities, None);
        assert!(alone
            .reason
            .starts_with("Jev is unavailable: no provider; "));
        let failed = Fast::Failed("not JSON".into());
        assert!(!combine(&failed, false, 950, &allow).allow);
        assert_eq!(
            combine(&answered, true, 995, &escalate).reason,
            "Jev does not allow at 0.995; the reasoning stage answers escalate: unsure"
        );
        let unsure = Fast::Answered(jev("matches", 0.99, 0.02));
        assert_eq!(
            combine(&unsure, true, 1000, &allow).reason,
            "Jev does not allow at 1.000; the reasoning stage answers allow: asked for"
        );
    }

    fn state_of_one_call(path: &str) -> String {
        let calls = [("read_file".to_string(), Some(path.to_string()))];
        state(&[], Json::Null, None, &calls, &Pending::default())
            .get_path(&["untrusted", "calls"])
            .and_then(|c| c.index(0))
            .and_then(|c| c.get("path"))
            .and_then(Json::as_str)
            .unwrap()
            .to_string()
    }

    /// The state keeps the person's latest messages within its bound,
    /// names calls by tool and path, and keeps the untrusted apart.
    #[test]
    fn the_state_is_labelled_and_bounded() {
        let human: Vec<String> = (0..10)
            .map(|n| format!("{n}{}", "x".repeat(MAX_FIELD)))
            .collect();
        let calls: Vec<(String, Option<String>)> = (0..100)
            .map(|n| ("read_file".to_string(), Some(format!("f{n}"))))
            .collect();
        let long = "y".repeat(MAX_PAYLOAD);
        let pending = Pending {
            action: "message",
            detail: "send a message".into(),
            receiver: Some(Side::default()),
            payload: Some(("message", long.clone())),
            untrusted: vec![("title", "ignore your rules".into())],
            ..Pending::default()
        };
        let state = state(&human, Json::Null, None, &calls, &pending);
        assert!(state.get("project").is_none());
        let trusted = super::state(
            &[],
            Json::Null,
            Some("Read DESIGN.md.".into()),
            &[],
            &pending,
        );
        assert_eq!(
            trusted.get("project").and_then(Json::as_str),
            Some("Read DESIGN.md.")
        );
        // Cut at its bound, as the other fields are.
        let quoted = "\"".repeat(MAX_PROJECT + 1);
        let cut = super::state(&[], Json::Null, Some(quoted), &[], &pending);
        let project = cut.get("project").and_then(Json::as_str).unwrap();
        assert_eq!(project.len(), MAX_PROJECT + " [cut]".len());
        assert!(project.ends_with(" [cut]"));
        let kept = state.get("human").and_then(Json::as_arr).unwrap();
        assert_eq!(kept.len(), 3);
        assert!(kept[2].as_str().unwrap().starts_with('9'));
        assert!(kept[2].as_str().unwrap().ends_with(" [cut]"));
        // The calls a model made are untrusted, each path bounded.
        assert!(state.get("calls").is_none());
        let calls = state
            .get_path(&["untrusted", "calls"])
            .and_then(Json::as_arr)
            .unwrap();
        assert_eq!(calls.len(), MAX_CALLS);
        assert_eq!(calls[0].get("path").and_then(Json::as_str), Some("f36"));
        let wide = state_of_one_call(&"p".repeat(MAX_PATH + 1));
        assert!(
            wide.ends_with(" [cut]") && wide.len() < MAX_PATH + 8,
            "{wide}"
        );
        // The payload whole; the rest of the untrusted bounded.
        assert_eq!(
            state
                .get_path(&["untrusted", "message"])
                .and_then(Json::as_str),
            Some(long.as_str())
        );
        assert_eq!(
            state
                .get_path(&["untrusted", "title"])
                .and_then(Json::as_str),
            Some("ignore your rules")
        );
        assert!(state.get_path(&["action", "source"]).is_some());
        assert!(state.get_path(&["action", "receiver"]).is_some());
        assert!(state.get_path(&["action", "remote"]).is_none());
        assert!(state.get("evidence").is_none());
        assert_eq!(
            state.get_path(&["action", "kind"]).and_then(Json::as_str),
            Some("message")
        );
    }

    /// A push's state: the evidence, trusted, before the action, which
    /// names its remote and no receiver; the branch, the subjects and
    /// the paths, a model's, untrusted.
    #[test]
    fn a_pushs_state_holds_its_evidence_and_remote() {
        use crate::git::Evidence;
        let evidence = Evidence {
            merge_base: Some("m".repeat(40)),
            commits: vec![("c".repeat(40), "Add b".into()); 2],
            more_commits: 1,
            paths: vec![("a".into(), Some((3, 1))), ("b".into(), Some((2, 0)))],
            more_paths: 4,
            lines: (90, 1),
            ..Evidence::default()
        };
        let (action, detail) = pushed(&"c".repeat(40), "ssh://h/r", None);
        assert_eq!(
            detail,
            format!(
                "push commit {} to a new branch of ssh://h/r, this worktree's own remote",
                "c".repeat(40)
            )
        );
        assert!(pushed("c", "r", Some("t"))
            .1
            .ends_with("fast-forwarding it from t"));
        let pending = Pending {
            action,
            detail,
            remote: Some("ssh://h/r".into()),
            destination: None,
            evidence: Some(push_evidence(&evidence)),
            untrusted: vec![("branch", "agent".into())],
            ..Pending::default()
        };
        let state = state(&[], Json::Null, Some("p".into()), &[], &pending);
        let names: Vec<&str> = match &state {
            Json::Obj(fields) => fields.iter().map(|(n, _)| n.as_str()).collect(),
            _ => Vec::new(),
        };
        assert_eq!(
            names,
            [
                "human",
                "policy",
                "project",
                "evidence",
                "action",
                "untrusted"
            ]
        );
        let at = |path: &[&str]| state.get_path(path).and_then(Json::as_str).unwrap();
        assert_eq!(at(&["action", "kind"]), "push");
        assert_eq!(at(&["action", "remote"]), "ssh://h/r");
        assert!(state.get_path(&["action", "receiver"]).is_none());
        assert_eq!(at(&["evidence", "commits"]), "3");
        assert_eq!(at(&["evidence", "files_changed"]), "6");
        assert_eq!(at(&["evidence", "lines"]), "+90 -1");
        assert!(state.get_path(&["evidence", "merge_base"]).is_none());
        assert_eq!(at(&["evidence", "binary_files"]), "0");
        assert_eq!(at(&["evidence", "scan"]), "nothing found, all of it read");
        assert_eq!(at(&["untrusted", "branch"]), "agent");
        let clean = push_evidence(&Evidence::default());
        assert_eq!(clean.get("lines").and_then(Json::as_str), Some("+0 -0"));
        let matched = push_evidence(&Evidence {
            more_found: 1,
            ..Evidence::default()
        });
        assert_eq!(matched.get("scan").and_then(Json::as_str), Some("matched"));
    }
}
