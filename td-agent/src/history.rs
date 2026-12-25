//! `history_search` and `history_read` (DESIGN.md §12): a conversation's
//! whole log as text, searched or read in pages, including everything
//! compaction later prunes from the model's view. Both run over a log's
//! events: the conversation's own in memory, another's as the store holds
//! it, a final line still being written left out.
//!
//! Every event renders as a header line (`#SEQ KIND TIME`) and its text.
//! The rendering is a pure function of the event, so a cursor into it,
//! a sequence number and a byte offset, means the same thing from one
//! page to the next. A tool result renders whole as the log keeps it. An
//! approval renders as its outcome and who decided it, never Jev's
//! probabilities or the reasoning stage's reason, so that a model cannot
//! tune itself against the classifier.

use crate::client;
use crate::store::{Effect, Event, Held, Kind, Role};

/// The most a page may take once escaped as a JSON string, which a log
/// line and a request carry it as: a page is cut shorter rather than
/// let a tool result pass what one log line holds.
pub const MAX_PAGE_ESCAPED: usize = 512 * 1024;
/// The bytes of an excerpt on either side of a match.
const EXCERPT: usize = 120;

/// The kinds of event `history_search` narrows to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Searchable {
    User,
    Orchestrator,
    Conversation,
    Schedule,
    Notice,
    Assistant,
    ToolCall,
    ToolResult,
    Approval,
    Compaction,
}

impl Searchable {
    pub const ALL: [Self; 10] = [
        Self::User,
        Self::Orchestrator,
        Self::Conversation,
        Self::Schedule,
        Self::Notice,
        Self::Assistant,
        Self::ToolCall,
        Self::ToolResult,
        Self::Approval,
        Self::Compaction,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Orchestrator => "orchestrator",
            Self::Conversation => "conversation",
            Self::Schedule => "schedule",
            Self::Notice => "notice",
            Self::Assistant => "assistant",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::Approval => "approval",
            Self::Compaction => "compaction",
        }
    }

    /// A kind by its word; `notification`, which a page names td-agent's
    /// news by, is a `notice` to search.
    pub fn parse(word: &str) -> Option<Self> {
        if word == "notification" {
            return Some(Self::Notice);
        }
        Self::ALL.into_iter().find(|k| k.word() == word)
    }
}

/// A time, seconds since the epoch, as UTC: `2026-10-02T17:22:05Z`.
pub fn utc(seconds: u64) -> String {
    td_civil::format_rfc3339_utc(i64::try_from(seconds).unwrap_or(i64::MAX))
}

/// An approval as a model sees it: its outcome and who decided it.
fn approval(outcome: &str, by: &str) -> String {
    format!("{outcome}, decided by {by}")
}

/// A message from another conversation's label, with why it started no
/// turn when it did not.
fn message(
    from: &crate::store::Id,
    role: Role,
    status: Option<&str>,
    held: Option<Held>,
) -> String {
    let label = client::label(from, role, status);
    match held {
        None => label,
        Some(Held::Paused) => format!("{label} (it started no turn: this conversation was paused)"),
        Some(Held::Budget) => {
            format!("{label} (it started no turn: the wake budget was spent)")
        }
    }
}

/// A schedule's firing's label, with why it started no turn.
fn fired(schedule: &str, author: Option<&crate::store::Id>, skipped: Option<&str>) -> String {
    let label = client::fired_label(schedule, author);
    match skipped {
        None => label,
        Some(why) => format!("{label} (it started no turn: {why})"),
    }
}

/// An event's kind as the header names it.
fn kind(event: &Event) -> &'static str {
    match &event.kind {
        Kind::User { .. } => "user",
        Kind::Message {
            role: Role::Orchestrator,
            ..
        } => "orchestrator",
        Kind::Message { .. } => "conversation",
        Kind::Fired { .. } => "schedule",
        Kind::Started { .. } => "started",
        Kind::Finished { .. } => "finished",
        Kind::Interrupted { .. } => "interrupted",
        Kind::Notice { .. } => "notice",
        Kind::Notification { .. } => "notification",
        Kind::Prefix { .. } => "prefix",
        Kind::Task { .. } => "task",
        Kind::TaskNote { .. } => "task_note",
        Kind::Review { .. } => "review",
        Kind::Request { .. } => "request",
        Kind::Assistant { .. } => "assistant",
        Kind::Usage { .. } => "usage",
        Kind::Title { .. } => "title",
        Kind::ToolCall { .. } => "tool_call",
        Kind::ToolResult { .. } => "tool_result",
        Kind::Todo { .. } => "todo",
        Kind::Retired { kind, .. } => match kind.as_str() {
            "undo" => "undo",
            "redo" => "redo",
            _ => "snapshot",
        },
        Kind::Process { .. } => "process",
        Kind::Ended { .. } => "ended",
        Kind::Mcp { .. } => "mcp",
        Kind::Compaction { .. } => "compaction",
        Kind::Pause { .. } => "pause",
        Kind::Choice { .. } => "choice",
        Kind::Routing { .. } => "routing",
        Kind::Approval { .. } => "approval",
    }
}

/// An MCP server's start, listing or failure, as td-agent says it; what
/// came from the server made visible (DESIGN.md §12, MCP servers).
pub fn mcp(server: &str, outcome: &crate::store::Served) -> String {
    use crate::store::Served;
    match outcome {
        Served::Listed {
            protocol,
            tools,
            left,
        } => {
            let names: Vec<String> = tools
                .iter()
                .filter_map(|tool| {
                    let parsed = td_json::parse(tool).ok()?;
                    let name = parsed.get("function")?.get("name")?.as_str()?;
                    Some(crate::tools::visible(name))
                })
                .collect();
            let mut text = format!(
                "MCP server {server} listed {} tools (protocol {}): {}",
                names.len(),
                crate::tools::visible(protocol),
                names.join(", ")
            );
            for why in left {
                text.push_str(&format!("\nleft out: {}", crate::tools::visible(why)));
            }
            text
        }
        Served::Same { of } => {
            format!("MCP server {server} started, its tools as listed at #{of}")
        }
        Served::Failed { why, tail } => {
            let mut text = format!("MCP server {server} failed: {}", crate::tools::visible(why));
            // Each of its lines marked, so none can pass for td-agent's.
            if let Some(tail) = tail {
                let tail = crate::conversation::framed(tail);
                text.push_str(&format!("\nthe end of its standard error:\n{tail}"));
            }
            text
        }
    }
}

/// An event rendered whole, as `history_read` pages it.
pub fn render(event: &Event) -> String {
    let body = match &event.kind {
        Kind::User { text, .. } => text.clone(),
        Kind::Message {
            from,
            role,
            text,
            status,
            held,
            ..
        } => format!("{}\n{text}", message(from, *role, status.as_deref(), *held)),
        Kind::Fired {
            schedule,
            author,
            text,
            skipped,
            ..
        } => format!(
            "{}\n{text}",
            fired(schedule, author.as_ref(), skipped.as_deref())
        ),
        Kind::Started {
            effect: Effect::Turn,
            of,
        } => format!("a turn began, for #{of}"),
        Kind::Started {
            effect: Effect::Compact,
            ..
        } => "the person compacted the conversation".to_string(),
        Kind::Started {
            effect: Effect::Review,
            ..
        } => "the person asked for a review with /review".to_string(),
        Kind::Finished {
            started, outcome, ..
        } => format!("#{started} ended: {outcome}"),
        Kind::Interrupted { started } => format!("#{started} was interrupted by a restart"),
        Kind::Notice { text } | Kind::Notification { text, .. } => text.clone(),
        Kind::Prefix { text } => format!("the request prefix changed ({} bytes)", text.len()),
        Kind::Task {
            call,
            agent,
            model,
            prompt,
            ..
        } => format!(
            "the {agent} sub-agent began on {model}, for the call at #{call}, asked:\n{prompt}"
        ),
        Kind::TaskNote { task, text } => format!("td-agent told the sub-agent at #{task}:\n{text}"),
        Kind::Review {
            revision,
            model,
            text,
            ..
        } => format!("{model}'s review of {revision}, which the person asked for:\n{text}"),
        Kind::Request {
            turn,
            purpose,
            bytes,
            ..
        } => format!(
            "a {} request of {bytes} bytes, each picture counted as its tokens, in the turn begun at #{turn}",
            purpose.word()
        ),
        Kind::Assistant {
            content,
            reasoning,
            calls,
            incomplete,
            finish,
            ..
        } => {
            let mut out = Vec::new();
            if let Some(reasoning) = reasoning.as_deref().filter(|r| !r.is_empty()) {
                out.push(format!("reasoning:\n{reasoning}"));
            }
            if let Some(content) = content.as_deref().filter(|c| !c.is_empty()) {
                out.push(content.to_string());
            }
            for call in calls {
                out.push(format!(
                    "tool call {} {}: {}",
                    call.id, call.name, call.arguments
                ));
            }
            if *incomplete {
                let why = match finish.as_str() {
                    "length" => "(incomplete: it reached its output limit before it answered, so it was never sent back)",
                    _ => "(incomplete: its stream broke off, so it was never sent back)",
                };
                out.push(why.into());
            }
            out.join("\n")
        }
        Kind::Usage {
            request,
            tokens,
            cost,
            ..
        } => format!(
            "#{request} took {} prompt tokens ({} cached) and {} completion tokens, costing {}",
            tokens.prompt,
            tokens.cached,
            tokens.completion,
            crate::cost::show(*cost)
        ),
        Kind::Title { text, .. } => format!("titled {text}"),
        Kind::ToolCall { reply, id, name } => format!("tool call {id} ({name}) of #{reply} began"),
        Kind::ToolResult {
            id,
            name,
            content,
            error,
            ..
        } => format!(
            "result of {id} ({name}){}:\n{content}",
            if *error { ", an error" } else { "" }
        ),
        Kind::Todo {
            cleared: true,
            items,
        } if items.is_empty() => "the person cleared the todo list".into(),
        Kind::Todo { items, .. } => crate::tools::todo_text(items),
        // An older td-agent's step snapshots and undo; none are made now.
        Kind::Retired { kind, .. } => {
            let a = if kind.starts_with('u') { "an" } else { "a" };
            format!("{a} {kind} record of an older td-agent")
        }
        Kind::Process {
            number,
            call,
            command,
        } => format!("background process p{number} started by #{call}: {command}"),
        Kind::Mcp {
            server, outcome, ..
        } => mcp(server, outcome),
        Kind::Ended {
            number,
            how,
            tail,
            held,
        } => {
            let mut text = format!("background process p{number} ended: {how}");
            match held {
                Some(Held::Paused) => {
                    text.push_str(" (it started no turn: this conversation was paused)")
                }
                Some(Held::Budget) => {
                    text.push_str(" (it started no turn: the wake budget was spent)")
                }
                None => {}
            }
            if let Some(tail) = tail {
                text.push_str(&format!("; the tail of its output:\n{tail}"));
            }
            text
        }
        Kind::Compaction { pruned, summary } => compacted(pruned, summary.as_ref()),
        Kind::Pause { paused: true } => "the person paused this conversation".into(),
        Kind::Pause { paused: false } => "the person resumed this conversation".into(),
        Kind::Choice { model, effort } => format!(
            "the person chose the model {} and the reasoning effort {}",
            model.as_deref().unwrap_or("by default"),
            effort.as_deref().unwrap_or("by default")
        ),
        Kind::Routing { routing } => format!(
            "the person chose the routing {}",
            routing.as_deref().unwrap_or("by default")
        ),
        Kind::Approval { outcome, by, .. } => approval(outcome, by),
    };
    format!(
        "#{} {} {}\n{body}\n",
        event.seq,
        kind(event),
        utc(event.time)
    )
}

/// What a compaction says of itself.
fn compacted(pruned: &[u64], summary: Option<&crate::store::Summarize>) -> String {
    match summary {
        Some(asked) => format!(
            "the conversation was compacted: a handoff summary was asked for, to stand, once answered, for what came before #{} in what the model is sent",
            asked.tail
        ),
        None => format!(
            "the conversation was compacted: {} older tool results are sent from here on as stubs that name where history_read finds them",
            pruned.len()
        ),
    }
}

/// What `history_search` searches of an event, by kind.
fn searchable(event: &Event) -> Vec<(Searchable, String)> {
    match &event.kind {
        Kind::User { text, .. } => vec![(Searchable::User, text.clone())],
        Kind::Fired {
            schedule,
            author,
            text,
            skipped,
            ..
        } => vec![(
            Searchable::Schedule,
            format!(
                "{}\n{text}",
                fired(schedule, author.as_ref(), skipped.as_deref())
            ),
        )],
        Kind::Message {
            from,
            role,
            text,
            status,
            held,
            ..
        } => {
            let kind = match role {
                Role::Orchestrator => Searchable::Orchestrator,
                Role::Conversation | Role::Desktop => Searchable::Conversation,
            };
            vec![(
                kind,
                format!("{}\n{text}", message(from, *role, status.as_deref(), *held)),
            )]
        }
        Kind::Compaction { pruned, summary } => {
            vec![(Searchable::Compaction, compacted(pruned, summary.as_ref()))]
        }
        // A notification is found as a notice is: `kinds` names both.
        Kind::Notice { text } | Kind::Notification { text, .. } => {
            vec![(Searchable::Notice, text.clone())]
        }
        Kind::Assistant {
            content,
            reasoning,
            calls,
            ..
        } => {
            let mut out = Vec::new();
            let text: Vec<&str> = [reasoning.as_deref(), content.as_deref()]
                .into_iter()
                .flatten()
                .filter(|t| !t.is_empty())
                .collect();
            if !text.is_empty() {
                out.push((Searchable::Assistant, text.join("\n")));
            }
            if !calls.is_empty() {
                let calls: Vec<String> = calls
                    .iter()
                    .map(|c| format!("{} {}: {}", c.id, c.name, c.arguments))
                    .collect();
                out.push((Searchable::ToolCall, calls.join("\n")));
            }
            out
        }
        Kind::ToolResult {
            id, name, content, ..
        } => vec![(
            Searchable::ToolResult,
            format!("result of {id} ({name}):\n{content}"),
        )],
        Kind::Approval { outcome, by, .. } => vec![(Searchable::Approval, approval(outcome, by))],
        _ => Vec::new(),
    }
}

/// `text` lowercased a character at a time, as the query is too
/// (`str::to_lowercase` gives a final sigma its own form), and for each
/// byte of that the byte of `text` its character began at, so a match
/// found case-insensitively is placed.
fn fold(text: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(text.len());
    let mut origin = Vec::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        for lower in c.to_lowercase() {
            folded.push(lower);
            origin.resize(folded.len(), at);
        }
    }
    (folded, origin)
}

/// The largest character boundary of `text` at or below `at`.
fn floor(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A bounded, one-line excerpt of `text` around byte `at`.
fn excerpt(text: &str, at: usize) -> String {
    let start = floor(text, at.saturating_sub(EXCERPT));
    let end = floor(text, at.saturating_add(EXCERPT));
    let mut out = String::new();
    if start > 0 {
        out.push('\u{2026}');
    }
    out.extend(text.get(start..end).unwrap_or_default().chars().map(|c| {
        if c.is_control() {
            ' '
        } else {
            c
        }
    }));
    if end < text.len() {
        out.push('\u{2026}');
    }
    out
}

/// `history_search` over `events`: those whose text holds every term of
/// `query`, case-insensitively, newest first, narrowed to `kinds` unless
/// that is empty, at most `limit` of them.
pub fn search(events: &[Event], query: &str, kinds: &[Searchable], limit: usize) -> String {
    let terms: Vec<String> = query.split_whitespace().map(|term| fold(term).0).collect();
    let mut hits = Vec::new();
    'events: for event in events.iter().rev() {
        for (kind, text) in searchable(event) {
            if !kinds.is_empty() && !kinds.contains(&kind) {
                continue;
            }
            let (folded, origin) = fold(&text);
            if !terms.iter().all(|term| folded.contains(term.as_str())) {
                continue;
            }
            let first = terms
                .first()
                .and_then(|term| folded.find(term.as_str()))
                .and_then(|at| origin.get(at).copied())
                .unwrap_or(0);
            hits.push(format!(
                "#{} {} {}: {}",
                event.seq,
                kind.word(),
                utc(event.time),
                excerpt(&text, first)
            ));
            if hits.len() >= limit {
                break 'events;
            }
            // One hit an event: its first kind that matches.
            continue 'events;
        }
    }
    if hits.is_empty() {
        return "No event matches.".into();
    }
    let mut out = format!(
        "{} {}, newest first; read one whole with history_read:",
        hits.len(),
        if hits.len() == 1 { "hit" } else { "hits" }
    );
    for hit in hits {
        out.push('\n');
        out.push_str(&hit);
    }
    out
}

/// The bytes `c` takes escaped in a JSON string.
fn escaped(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// `history_read` over `events`: the events from sequence number `from`,
/// `offset` bytes into the first's rendering, at most `count` of them and
/// `max_bytes` of text, ending with the cursor to go on from or saying
/// the log ends. A page never splits a character, and always takes at
/// least one, so a cursor always moves on.
pub fn read(
    events: &[Event],
    from: u64,
    offset: u64,
    count: usize,
    max_bytes: usize,
) -> Result<String, String> {
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Err("the log has no events yet".into());
    };
    let Some(mut at) = events.iter().position(|e| e.seq == from) else {
        return Err(format!(
            "#{from} is not in the log, which runs from #{} to #{}",
            first.seq, last.seq
        ));
    };
    let mut page = String::new();
    let (mut room, mut escaped_room) = (max_bytes, MAX_PAGE_ESCAPED);
    let mut offset = usize::try_from(offset).unwrap_or(usize::MAX);
    let mut taken = 0usize;
    let cursor = loop {
        let Some(event) = events.get(at) else {
            break None;
        };
        let text = render(event);
        if offset > text.len() {
            return Err(format!(
                "offset {offset} is past #{}, which renders as {} bytes",
                event.seq,
                text.len()
            ));
        }
        let start = floor(&text, offset);
        let rest = text.get(start..).unwrap_or_default();
        let mut end = 0usize;
        for (index, c) in rest.char_indices() {
            let (raw, esc) = (c.len_utf8(), escaped(c));
            let first_char = page.is_empty() && index == 0;
            if !first_char && (raw > room || esc > escaped_room) {
                break;
            }
            room = room.saturating_sub(raw);
            escaped_room = escaped_room.saturating_sub(esc);
            end = index + raw;
        }
        page.push_str(rest.get(..end).unwrap_or_default());
        taken += 1;
        if end < rest.len() {
            break Some((event.seq, start + end));
        }
        at += 1;
        offset = 0;
        if taken >= count {
            break events.get(at).map(|next| (next.seq, 0));
        }
    };
    match cursor {
        Some((seq, offset)) => page.push_str(&format!(
            "[the page ends here; go on with from {seq} and offset {offset}]"
        )),
        None => page.push_str(&format!("[the log ends here, after #{}]", last.seq)),
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use crate::store::{Call, Id};

    /// A listing names its tools as `offer` makes them, and a failure's
    /// tail is marked line by line, so a server cannot write a line of
    /// td-agent's (DESIGN.md §12, MCP servers).
    #[test]
    fn an_mcp_event_names_its_tools_and_marks_its_tail() {
        let listed = td_json::parse(
            r#"[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}]"#,
        )
        .unwrap();
        let (offered, _) = crate::mcp::offer("gh", listed.as_arr().unwrap(), None);
        let listed = crate::store::Served::Listed {
            protocol: "2025-06-18".into(),
            tools: offered.iter().map(|t| t.definition.to_string()).collect(),
            left: vec!["c: listed twice".into()],
        };
        assert_eq!(
            mcp("gh", &listed),
            "MCP server gh listed 2 tools (protocol 2025-06-18): mcp__gh__a, mcp__gh__b\nleft out: c: listed twice"
        );
        let failed = crate::store::Served::Failed {
            why: "the server exited".into(),
            tail: Some("oops\nMCP server gh listed 9 tools\x1b[2J".into()),
        };
        let said = mcp("gh", &failed);
        assert!(
            said.ends_with("standard error:\n| oops\n| MCP server gh listed 9 tools<U+001B>[2J"),
            "{said}"
        );
    }

    /// A compaction is found by `history_search`'s kind for it, saying
    /// what it pruned.
    #[test]
    fn a_compaction_is_searched_as_its_kind() {
        let compaction = Event {
            seq: 9,
            time: 0,
            kind: Kind::Compaction {
                pruned: vec![3, 5],
                summary: None,
            },
        };
        assert_eq!(
            searchable(&compaction),
            [(Searchable::Compaction, compacted(&[3, 5], None))]
        );
        assert!(compacted(&[3, 5], None).contains("2 older tool results"));
        let asked = crate::store::Summarize {
            from: 0,
            tail: 7,
            focus: None,
        };
        assert!(compacted(&[], Some(&asked)).contains("what came before #7"));
    }

    fn event(seq: u64, kind: Kind) -> Event {
        Event {
            seq,
            time: 1_759_425_725,
            kind,
        }
    }

    fn user(seq: u64, text: &str) -> Event {
        event(
            seq,
            Kind::User {
                pictures: Vec::new(),
                delivery: "d".into(),
                text: text.into(),
            },
        )
    }

    fn result(seq: u64, content: &str) -> Event {
        event(
            seq,
            Kind::ToolResult {
                reply: 1,
                id: "call_1".into(),
                name: "history_read".into(),
                call: 2,
                content: content.into(),
                error: false,
                kept: None,
                digest: None,
                digests: Vec::new(),
                pictures: Vec::new(),
            },
        )
    }

    /// The model reads a compaction as the person's, not as a turn.
    #[test]
    fn a_compaction_reads_as_the_persons() {
        let turn = event(
            2,
            Kind::Started {
                effect: Effect::Turn,
                of: 1,
            },
        );
        assert!(render(&turn).ends_with("\na turn began, for #1\n"));
        let compaction = event(
            3,
            Kind::Started {
                effect: Effect::Compact,
                of: 2,
            },
        );
        assert!(render(&compaction).ends_with("\nthe person compacted the conversation\n"));
    }

    #[test]
    fn times_are_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_759_425_725), "2025-10-02T17:22:05Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(4_107_542_399), "2100-02-28T23:59:59Z");
    }

    #[test]
    fn a_search_matches_every_term_case_insensitively_newest_first() {
        let events = vec![
            user(1, "The Build failed on Tuesday"),
            user(2, "the build passed"),
            result(3, "FAILED: build of td-agent"),
            user(4, "nothing here"),
            event(
                5,
                Kind::Assistant {
                    request: 4,
                    content: Some("I will look at the build.".into()),
                    reasoning: None,
                    details: None,
                    finish: "tool_calls".into(),
                    incomplete: false,
                    calls: vec![Call {
                        id: "call_9".into(),
                        name: "history_search".into(),
                        arguments: r#"{"query":"failed build"}"#.into(),
                    }],
                },
            ),
        ];
        let found = search(&events, "build FAILED", &[], 20);
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(
            lines[0],
            "3 hits, newest first; read one whole with history_read:"
        );
        assert!(
            lines[1].starts_with("#5 tool_call 2025-10-02T17:22:05Z: "),
            "{found}"
        );
        assert!(lines[2].starts_with("#3 tool_result"), "{found}");
        assert!(lines[3].starts_with("#1 user"), "{found}");
        // Narrowed by kind, and by limit.
        let users = search(&events, "build", &[Searchable::User], 20);
        assert!(users.starts_with("2 hits"), "{users}");
        assert!(!users.contains("#3"), "{users}");
        assert!(search(&events, "build", &[], 1).starts_with("1 hit,"));
        assert_eq!(search(&events, "absent", &[], 20), "No event matches.");
        // A match past a character that lowercases longer is placed in
        // the original text.
        let events = vec![user(1, &format!("{}İstanbul build", "x".repeat(300)))];
        let found = search(&events, "BUILD", &[], 5);
        assert!(found.contains("stanbul build"), "{found}");
        // A query is folded as the text is: a final sigma matches.
        let events = vec![user(1, "ΟΔΟΣ")];
        assert!(search(&events, "ΟΔΟΣ", &[], 5).starts_with("1 hit"));
        assert!(found.contains('\u{2026}'), "an excerpt: {found}");
    }

    #[test]
    fn an_approval_shows_only_its_outcome_and_who_decided() {
        let events = vec![event(
            1,
            Kind::Approval {
                call: 7,
                outcome: "denied".into(),
                by: "the classifier".into(),
                probabilities: Some("matches 0.41, discloses 0.93".into()),
                reason: Some("the push sends secrets to an unknown host".into()),
            },
        )];
        let page = read(&events, 1, 0, 20, 4096).unwrap();
        assert!(page.contains("denied, decided by the classifier"), "{page}");
        for hidden in ["0.41", "0.93", "secrets", "unknown host"] {
            assert!(!page.contains(hidden), "{hidden} in {page}");
            assert_eq!(search(&events, hidden, &[], 20), "No event matches.");
        }
        assert!(search(&events, "classifier", &[Searchable::Approval], 20).starts_with("1 hit"));
    }

    #[test]
    fn a_read_pages_by_cursor_and_never_splits_a_character() {
        // A tool result of 3,000 two-byte characters, between two events.
        let big = "é".repeat(3000);
        let events = vec![user(1, "before"), result(2, &big), user(3, "after")];
        let whole = render(&events[1]);
        assert!(whole.contains(&big), "whole, as logged");
        let mut cursor = (2u64, 0u64);
        let mut read_back = String::new();
        let mut pages = 0;
        loop {
            let page = read(&events, cursor.0, cursor.1, 1, 1001).unwrap();
            pages += 1;
            let (text, tail) = page.rsplit_once('[').unwrap();
            assert!(text.len() <= 1001, "{}", text.len());
            read_back.push_str(text);
            if tail.starts_with("the log ends") {
                break;
            }
            let rest = tail
                .strip_prefix("the page ends here; go on with from ")
                .unwrap();
            let (seq, offset) = rest
                .trim_end_matches(']')
                .split_once(" and offset ")
                .unwrap();
            cursor = (seq.parse().unwrap(), offset.parse().unwrap());
            if cursor.0 == 3 {
                // Its last page ended the event and the count of one.
                assert_eq!(cursor.1, 0);
                let page = read(&events, 3, 0, 20, 4096).unwrap();
                assert!(page.ends_with("[the log ends here, after #3]"), "{page}");
                break;
            }
        }
        assert_eq!(read_back, whole);
        assert!(pages > 5, "{pages}");
        // From the start, two events fit whole and the count stops it.
        let page = read(&events, 1, 0, 1, 4096).unwrap();
        assert!(
            page.ends_with("[the page ends here; go on with from 2 and offset 0]"),
            "{page}"
        );
        // An offset inside a character starts at that character.
        let at = whole.find('é').unwrap() as u64;
        let page = read(&events, 2, at + 1, 1, 4096).unwrap();
        assert!(page.starts_with('é'), "{page}");
        // A page always takes a character, even past max_bytes.
        // "#1 user TIME\n" is 29 bytes, so 30 is inside the é after it.
        let page = read(&[user(1, "é")], 1, 30, 1, 1).unwrap();
        assert_eq!(
            page,
            "é[the page ends here; go on with from 1 and offset 31]"
        );
        assert!(read(&events, 9, 0, 1, 10)
            .unwrap_err()
            .contains("runs from #1 to #3"));
        assert!(read(&events, 1, 10_000, 1, 10)
            .unwrap_err()
            .contains("past #1"));
        assert!(read(&[], 1, 0, 1, 10).is_err());
    }

    #[test]
    fn a_page_is_cut_short_rather_than_let_its_escaping_pass_a_log_line() {
        let controls = "\u{1}".repeat(200 * 1024);
        let events = vec![result(1, &controls)];
        let page = read(&events, 1, 0, 1, 256 * 1024).unwrap();
        let (text, _) = page.rsplit_once('[').unwrap();
        let escaped_len: usize = text.chars().map(escaped).sum();
        assert!(escaped_len <= MAX_PAGE_ESCAPED, "{escaped_len}");
        assert!(
            page.contains("go on with from 1 and offset"),
            "cut, with a cursor"
        );
    }

    #[test]
    fn messages_and_held_messages_render_with_their_labels() {
        let from = Id::parse(&"a".repeat(32)).unwrap();
        let events = vec![event(
            1,
            Kind::Message {
                delivery: "d".into(),
                from: from.clone(),
                role: Role::Conversation,
                text: "the tests pass".into(),
                status: Some("done".into()),
                held: Some(Held::Budget),
            },
        )];
        let page = read(&events, 1, 0, 1, 4096).unwrap();
        assert!(page.starts_with("#1 conversation "), "{page}");
        assert!(
            page.contains(&format!("a report from conversation {from}, status done")),
            "{page}"
        );
        assert!(page.contains("wake budget"), "{page}");
        assert!(search(&events, "tests pass", &[Searchable::Conversation], 5).starts_with("1 hit"));
        assert!(search(&events, "tests", &[Searchable::Orchestrator], 5).starts_with("No event"));
    }
}
