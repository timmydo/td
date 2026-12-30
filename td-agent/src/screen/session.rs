//! Desktop decisions run on the broker loop, independent of model workers.
//! A channel lives for one deferred tool result or one hands-free session.

use super::{connect, ENDPOINT};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) struct Channel {
    socket: UnixStream,
    frame: [u8; 3 + td_agent_prompt::PEAK_BYTES],
    used: usize,
}

impl Channel {
    pub(super) fn new(socket: UnixStream) -> Option<Self> {
        socket.set_nonblocking(true).ok()?;
        Some(Self {
            socket,
            frame: [0; 3 + td_agent_prompt::PEAK_BYTES],
            used: 0,
        })
    }

    // The compositor only sends another sample after the previous decision.
    fn poll(&mut self, decide: impl FnOnce(u8, &[u8]) -> Option<u8>) -> Option<()> {
        loop {
            let (&kind, rest) = self.frame.split_first()?;
            let (len, data) = rest.split_first_chunk::<2>()?;
            let end = 3 + usize::from(u16::from_be_bytes(*len));
            if self.used >= 3 && self.used == end {
                let answer = decide(kind, data.get(..end - 3)?)?;
                self.used = 0;
                return self.socket.write_all(&[answer]).ok();
            }
            let end = if self.used < 3 { 3 } else { end };
            match self.socket.read(self.frame.get_mut(self.used..end)?) {
                Ok(0) => return None,
                Ok(n) => self.used += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Some(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }
}

pub(crate) struct Voice(Channel);

impl Voice {
    pub(crate) fn attach() -> Option<(Self, bool)> {
        let mut stream = connect(Path::new(ENDPOINT), 16)?;
        let mut accepted = [0];
        stream.read_exact(&mut accepted).ok()?;
        if !matches!(accepted, [1] | [2]) {
            return None;
        }
        Some((Self(Channel::new(stream)?), accepted == [2]))
    }

    pub(crate) fn poll(slot: &mut Option<Self>) {
        if let Some(voice) = slot {
            if voice.0.poll(voice_turn).is_none() {
                *slot = None;
            }
        }
    }
}

fn voice_turn(kind: u8, peaks: &[u8]) -> Option<u8> {
    if kind == b'A' && peaks.is_empty() {
        return Some(b'P'); // Play the answer and listen again.
    }
    let (blocks, rest) = peaks.as_chunks::<16>();
    if !matches!(kind, b'V' | b'H')
        || !rest.is_empty()
        || blocks.len() > td_agent_prompt::VOICE_BLOCKS
    {
        return None;
    }
    let (mut sound, mut quiet, mut speaking) = (0, 0, false);
    for block in blocks {
        if block
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|p| u16::from_be_bytes(**p) >= 384)
            .count()
            >= 2
        {
            sound += 1;
            quiet = 0;
            speaking |= sound >= 2;
        } else {
            sound = 0;
            quiet += 1;
        }
    }
    Some(match (speaking, kind) {
        (true, b'H') => b'S',
        (true, _) if quiet >= 10 => b'S',
        (true, _) => b'I',
        (false, b'H') => b'R',
        _ => b'W',
    })
}

/// Steps in a row that ran nothing new before the next one is the last.
const MAX_REFUSALS: u8 = 6;
const DROPPED: &str =
    "This older result was dropped to save room. Call again only if you still need it.";

// A provider can refuse a request whose earlier arguments are not an
// object. The call's result says what was wrong with these.
fn sent_arguments(call: &crate::store::Call) -> &str {
    let arguments = call.arguments.as_str();
    let whole = arguments.len() <= super::most_arguments(&call.name)
        && !arguments.trim().is_empty()
        && crate::tools::arguments_json(arguments).is_ok_and(|a| a.as_obj().is_some());
    if whole {
        arguments
    } else {
        "{}"
    }
}

enum After {
    Dispatch,
    ListWindows,
    Browser,
}

pub(super) struct FollowUp {
    channel: Channel,
    after: After,
    replied: Option<Instant>,
    terminal: Option<(Instant, [u8; 32])>,
}

impl FollowUp {
    fn new(socket: UnixStream, command: &str) -> Option<Self> {
        let after = match command {
            "TERMINAL" => After::ListWindows,
            _ if td_agent_prompt::AppRequest::parse(command).is_some() => After::ListWindows,
            _ if command.starts_with("KEY ") || command.starts_with("TYPE ") => After::ListWindows,
            _ if command.starts_with("WEB ") => After::Browser,
            _ => After::Dispatch,
        };
        Some(Self {
            channel: Channel::new(socket)?,
            after,
            replied: None,
            terminal: None,
        })
    }

    pub(super) fn poll(&mut self, now: Instant) -> Option<()> {
        let terminal = &mut self.terminal;
        self.channel.poll(|kind, data| match kind {
            b'T' => {
                let text = std::str::from_utf8(data).ok()?;
                let mut hash = crate::sha256::Sha256::new();
                hash.update(data);
                let digest = hash.finalize();
                if terminal.is_none_or(|(_, last)| last != digest) {
                    *terminal = Some((now, digest));
                }
                let elapsed = now.saturating_duration_since(terminal.as_ref()?.0);
                Some(if settled(text, elapsed) { b'S' } else { b'W' })
            }
            b'Q' if matches!(self.after, After::Browser) && data.is_empty() => {
                // WEB receives a reply before paint and has no native revision.
                let since = *self.replied.get_or_insert(now);
                Some(
                    if now.saturating_duration_since(since) < Duration::from_millis(350) {
                        b'W'
                    } else {
                        b'L'
                    },
                )
            }
            b'Q' | b'N' | b'X' if data.is_empty() => Some(b'L'),
            b'P' => {
                let elapsed = u32::from_be_bytes(data.try_into().ok()?);
                Some(if elapsed >= 2000 { b'L' } else { b'W' })
            }
            b'D' | b'R' => {
                let elapsed = u32::from_be_bytes(data.try_into().ok()?);
                let delay = if kind == b'R' { 2350 } else { 350 };
                Some(if elapsed < delay {
                    b'W'
                } else if matches!(self.after, After::ListWindows) {
                    b'L'
                } else {
                    b'C'
                })
            }
            _ => None,
        })
    }
}

pub(crate) fn settled(text: &str, elapsed: Duration) -> bool {
    let has = |needle: &str| {
        text.as_bytes()
            .windows(needle.len())
            .any(|v| v.eq_ignore_ascii_case(needle.as_bytes()))
    };
    if text.trim().is_empty() || has("esc to interrupt") || has("esc to cancel") || has("working (")
    {
        return false;
    }
    let question = has("would you like") || has("press enter") || has("awaiting input");
    elapsed >= Duration::from_secs(if question { 1 } else { 6 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    Finish,
    Continue,
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) targets: td_agent_prompt::ActionTargets,
    actions: Vec<[u8; 32]>,
    pending: Option<[u8; 32]>,
    closed: bool,
    pub(super) limit: Option<u64>,
    pub(super) activity: Vec<super::log::Step>,
    pub(super) replies: Vec<super::log::Reply>,
    /// The call whose result the seat's next observation carries.
    pub(super) running: Option<usize>,
    /// How many bytes of earlier calls and results a request may carry.
    pub(super) room: usize,
    /// No spending is left for a round after this one.
    pub(super) last_affordable: bool,
    pub(super) refusals: u8,
    pub(super) answer: Option<String>,
    pub(super) offers: super::native::Offers,
    pub(super) skills: super::skill::Catalog,
    command: String,
    refreshed: bool,
    observation: Option<[u8; 32]>,
    repeated: bool,
    log: String,
    last_read: String,
    read_round: Option<u64>,
    quotes: String,
    quoted: usize,
    pub(super) final_round: bool,
}

impl Progress {
    pub(super) fn follow_up(&self, stream: UnixStream) -> Option<FollowUp> {
        FollowUp::new(stream, &self.command)
    }

    pub(super) fn stalled(&self, next: &str) -> bool {
        self.repeated && next.strip_prefix("MORE ") == Some(self.command.as_str())
    }

    // A re-list can renumber a window. Bind the operation and its arguments
    // to the seat's opaque target instead of the temporary number.
    fn action_key(&self, command: &str) -> Option<[u8; 32]> {
        let command = command
            .strip_prefix("MORE ")
            .unwrap_or(command)
            .trim_ascii();
        let (verb, rest) = command.split_once(' ')?;
        let (layout, windows) = self.targets.split_first()?;
        let (views, surfaces) = windows.split_first_chunk::<8>()?;
        let (target, args) = match verb {
            "OPEN" | "SPLIT" | "TILE" | "SWITCH" => (layout, rest),
            "MOVE" => {
                let (workspace, slot) = rest.split_once(' ')?;
                (
                    surfaces.get(slot.parse::<usize>().ok()?.checked_sub(1)?)?,
                    workspace,
                )
            }
            "APP" | "WEB" | "KEYS" | "TYPE" | "KEY" | "CLICK" | "POINT" | "UP" | "DOWN"
            | "FOCUS" => {
                let (slot, args) = rest.split_once(' ').unwrap_or((rest, ""));
                let n = slot.parse::<usize>().ok()?.checked_sub(1)?;
                // APP arguments already include the native revision.
                (
                    if verb == "APP" {
                        surfaces.get(n)?
                    } else {
                        views.get(n)?
                    },
                    args,
                )
            }
            _ => return None,
        };
        let mut digest = crate::sha256::Sha256::new();
        digest.update(target);
        digest.update(verb.as_bytes());
        digest.update(b" ");
        digest.update(args.as_bytes());
        Some(digest.finalize())
    }

    pub(super) fn plan(
        &mut self,
        admission: &td_alloc::Alloc,
        command: &str,
    ) -> Result<Plan, &'static str> {
        if self.closed {
            return Err("This desktop task has finished.");
        }
        if self.stalled(command) {
            return Err("Stopped a repeated lookup with unchanged results. Try a different action or ask again after the desktop changes.");
        }
        let follow = command == "LOOK"
            || command.starts_with("MORE ")
            || super::Instructions::local_command(command);
        let action = self.action_key(command);
        if action.is_some_and(|key| self.actions.contains(&key)) {
            return Err("Stopped before repeating an action on an unchanged target.");
        }
        if !follow {
            self.closed = true;
            return Ok(Plan::Finish);
        }
        if self.final_round {
            return Err("Desktop task reached its step limit. Ask again to continue.");
        }
        if command == "MORE RELIST" && self.refreshed {
            return Err("App action unavailable. Call list_windows and use an action it lists.");
        }
        self.sent(admission, command)
            .ok_or(super::INTERRUPTED_TASK)?;
        self.pending = action;
        Ok(Plan::Continue)
    }

    /// Sets the task to continue after a call that was not run, or says
    /// that it cannot.
    pub(super) fn correct(&mut self, admission: &td_alloc::Alloc) -> Option<()> {
        if self.closed || self.final_round {
            return None;
        }
        self.pending = None;
        self.sent(admission, "MORE CONTINUE")
    }

    fn changes_view(&self) -> bool {
        self.command.starts_with("APP ") || self.command.starts_with("WEB ")
    }

    pub(super) fn sent(&mut self, admission: &td_alloc::Alloc, command: &str) -> Option<()> {
        if command == "MORE RELIST" && std::mem::replace(&mut self.refreshed, true) {
            return None;
        }
        self.read_round = None;
        self.command.clear();
        let command = command.strip_prefix("MORE ").unwrap_or(command);
        // Keep the operation in progress, never the proposed form text.
        let command = match command.split_once(" draft ") {
            Some((window, _)) if window.starts_with("WEB ") && window.len() == 5 => {
                command.get(..window.len() + " draft".len())?
            }
            _ => command,
        };
        td_alloc::push_str_in(admission, &mut self.command, command).ok()
    }

    // Keep only a verbatim excerpt of this read. Never keep model-authored
    // notes as evidence or consult excerpts when choosing available actions.
    pub(super) fn keep_quote(
        &mut self,
        admission: &td_alloc::Alloc,
        window: u64,
        quote: &str,
    ) -> Option<()> {
        let round = self.read_round?;
        if self.quoted >= 6 || self.command.strip_prefix("READ ")?.parse::<u64>().ok()? != window {
            return None;
        }
        let (label, data) = self
            .last_read
            .strip_prefix("\nUntrusted result from td-web window ")?
            .split_once('\n')?;
        let (header, rest) = data.strip_prefix("Page tab ")?.split_once('\n')?;
        let (tab, offset) = header.split_once(" offset ")?;
        let tab = tab.parse::<u8>().ok()?;
        let offset = offset.parse::<u64>().ok()?;
        let (_, page) = rest.split_once("Page text (numbered links)\n")?;
        if label.parse::<u64>().ok()? != window || !page.contains(quote) {
            return None;
        }
        td_alloc::write_fmt_in(admission, &mut self.quotes,
            format_args!("\nUntrusted excerpt from read {round}, window {window} tab {tab} offset {offset}\n{quote}\n")
        ).ok()?;
        self.quoted += 1;
        self.read_round = None;
        Some(())
    }

    /// Adds to the result of the call made last.
    pub(super) fn remember(&mut self, admission: &td_alloc::Alloc, new: &str) -> Option<()> {
        let step = self.activity.last_mut()?;
        td_alloc::push_str_in(admission, &mut step.output, new).ok()
    }

    /// Records a call of the latest reply.
    pub(super) fn called(
        &mut self,
        admission: &td_alloc::Alloc,
        call: &crate::store::Call,
    ) -> Option<&mut super::log::Step> {
        let copy = |s: &str| td_alloc::string_in(admission, s).ok();
        let step = super::log::Step {
            reply: self.replies.len().checked_sub(1),
            call: crate::store::Call {
                id: copy(&call.id)?,
                name: copy(&call.name)?,
                arguments: copy(&call.arguments)?,
            },
            decisions: Vec::new(),
            result: super::log::REQUESTED,
            output: String::new(),
            seen: String::new(),
            time: crate::store::now(),
            error: false,
            dropped: false,
        };
        td_alloc::push_in(admission, &mut self.activity, step).ok()?;
        self.activity.last_mut()
    }

    /// The step, counted from one, that already answered this same call and
    /// whose result the model can still see.
    pub(super) fn answered(&self, call: &crate::store::Call) -> Option<usize> {
        self.activity
            .iter()
            .position(|s| {
                s.call.name == call.name
                    && s.call.arguments == call.arguments
                    && s.result == super::log::COMPLETED
                    && !s.dropped
            })
            .map(|at| at + 1)
    }

    // A summary is asked for without tools, so its request has no messages
    // for the earlier calls. Give what fits of them, the latest first.
    fn earlier(
        &self,
        admission: &td_alloc::Alloc,
        out: &mut String,
        watch: Option<usize>,
        room: usize,
    ) -> Option<()> {
        const HEADER: &str = "\nEarlier results in this task\n";
        let mut available = room.saturating_sub(HEADER.len());
        // The watch's own result is already there.
        let steps = watch
            .and_then(|at| self.activity.get(..at))
            .unwrap_or_default();
        let mut start = steps.len();
        for step in steps.iter().rev() {
            let size = step.call.name.len() + step.result.len() + step.output.len() + 5;
            let Some(rest) = available.checked_sub(size) else {
                break;
            };
            available = rest;
            start -= 1;
        }
        for (n, step) in steps.iter().skip(start).enumerate() {
            td_alloc::write_fmt_in(
                admission,
                out,
                format_args!(
                    "{}{} - {}\n{}\n",
                    if n == 0 { HEADER } else { "" },
                    step.call.name,
                    step.result,
                    step.output
                ),
            )
            .ok()?;
        }
        Some(())
    }

    fn carried(&self) -> usize {
        let replies = self.replies.iter().filter(|r| !r.forgotten).map(|r| {
            let text = [&r.content, &r.details].into_iter().flatten();
            64 + text.filter(|_| !r.bare).map(String::len).sum::<usize>()
        });
        let steps = self.activity.iter().filter_map(|s| {
            let reply = self.replies.get(s.reply?)?;
            (!reply.forgotten).then(|| {
                let output = if s.dropped && !s.output.is_empty() {
                    DROPPED.len()
                } else {
                    s.output.len()
                };
                160 + 2 * s.call.id.len()
                    + s.call.name.len()
                    + sent_arguments(&s.call).len()
                    + s.result.len()
                    + output
            })
        });
        replies.chain(steps).sum()
    }

    // Results go before the calls that asked for them, oldest first, and the
    // latest exchange stays. Freeing a quarter at once keeps the start of the
    // request the same for several rounds, which a provider can then cache.
    fn trim(&mut self) {
        let Some(last) = self.replies.len().checked_sub(1) else {
            return;
        };
        if self.carried() <= self.room {
            return;
        }
        let target = self.room / 4 * 3;
        for forget in [false, true] {
            for index in 0..last {
                if self.carried() <= target {
                    return;
                }
                if let Some(reply) = self.replies.get_mut(index) {
                    reply.bare = true;
                    reply.forgotten |= forget;
                }
                for step in self.activity.iter_mut().filter(|s| s.reply == Some(index)) {
                    step.dropped = true;
                }
            }
        }
        if self.carried() > self.room {
            if let Some(reply) = self.replies.last_mut() {
                reply.bare = true;
            }
            // Of several lookups in the latest reply keep the first ones.
            for at in (1..self.activity.len()).rev() {
                let first = self
                    .activity
                    .iter()
                    .position(|s| s.reply == Some(last))
                    .unwrap_or(at);
                if at <= first || self.carried() <= self.room {
                    break;
                }
                if let Some(step) = self.activity.get_mut(at) {
                    step.dropped = true;
                }
            }
        }
    }

    /// The task's earlier replies and the results of their calls as chat
    /// messages, each followed by a comma.
    pub(super) fn messages(&mut self, admission: &td_alloc::Alloc) -> Option<String> {
        use super::Quoted;
        self.trim();
        let mut out = String::new();
        for (index, reply) in self.replies.iter().enumerate() {
            let steps = || self.activity.iter().filter(move |s| s.reply == Some(index));
            if reply.forgotten || steps().next().is_none() {
                continue;
            }
            td_alloc::push_str_in(admission, &mut out, r#"{"role":"assistant","content":"#).ok()?;
            match reply
                .content
                .as_deref()
                .filter(|s| !s.is_empty() && !reply.bare)
            {
                Some(text) => {
                    td_alloc::write_fmt_in(admission, &mut out, format_args!("{}", Quoted(text)))
                        .ok()?
                }
                None => td_alloc::push_str_in(admission, &mut out, "null").ok()?,
            }
            for (n, step) in steps().enumerate() {
                td_alloc::write_fmt_in(
                    admission,
                    &mut out,
                    format_args!(
                        r#"{}{{"id":{},"type":"function","function":{{"name":{},"arguments":{}}}}}"#,
                        if n == 0 { r#","tool_calls":["# } else { "," },
                        Quoted(&step.call.id),
                        Quoted(&step.call.name),
                        Quoted(sent_arguments(&step.call))
                    ),
                )
                .ok()?;
            }
            td_alloc::push_str_in(admission, &mut out, "]").ok()?;
            if let Some(details) = reply.details.as_deref().filter(|_| !reply.bare) {
                td_alloc::write_fmt_in(
                    admission,
                    &mut out,
                    format_args!(r#","reasoning_details":{details}"#),
                )
                .ok()?;
            }
            td_alloc::push_str_in(admission, &mut out, "},").ok()?;
            for step in steps() {
                let output = if step.dropped && !step.output.is_empty() {
                    DROPPED
                } else {
                    &step.output
                };
                let text =
                    td_alloc::format_in(admission, format_args!("{}\n{output}", step.result))
                        .ok()?;
                td_alloc::write_fmt_in(
                    admission,
                    &mut out,
                    format_args!(
                        r#"{{"role":"tool","tool_call_id":{},"content":{}}},"#,
                        Quoted(&step.call.id),
                        Quoted(&text)
                    ),
                )
                .ok()?;
            }
        }
        Some(out)
    }

    // Only the compositor's fixed header can mark a step as performed.
    // Window data, including anything resembling another header, is opaque.
    pub(super) fn context(
        &mut self,
        admission: &td_alloc::Alloc,
        round: u64,
        context: &mut String,
    ) -> Option<()> {
        self.read_round = None;
        if !context.starts_with("Navigation choices\n") {
            return Some(());
        }
        let (_, after) = context.split_once("\nRound ")?;
        let (counts, body) = after.split_once('\n')?;
        let (current, limit) = counts.split_once('/')?;
        let limit = limit.parse::<u64>().ok()?;
        if !(2..=96).contains(&limit)
            || !(1..=limit).contains(&round)
            || self.limit.is_some_and(|previous| previous != limit)
            || current.parse::<u64>().ok()? != round
        {
            return None;
        }
        self.limit = Some(limit);
        let status = body.strip_prefix("Result ")?;
        let (header, data) = status.split_once('\n')?;
        let (result, size) = header.split_once(' ')?;
        let (new, windows) = data.split_at_checked(size.parse().ok()?)?;
        let prefix = context.get(..context.len().checked_sub(body.len())?)?;
        let result = if self.command == "RELIST" && result == "ok" {
            "skipped"
        } else {
            result
        };
        self.closed = result == "summary";
        if let Some(key) = self.pending.take().filter(|_| result != "skipped") {
            td_alloc::push_in(admission, &mut self.actions, key).ok()?;
        }
        let lookup = matches!(
            self.command.split(' ').next(),
            Some("LIST" | "APPS" | "READ" | "VIEWS" | "TERM" | "SEARCH")
        );
        let observation = (lookup && matches!(result, "ok" | "replied")).then(|| {
            let mut hash = crate::sha256::Sha256::new();
            for part in [self.command.as_str(), new, windows] {
                hash.update(&part.len().to_be_bytes());
                hash.update(part.as_bytes());
            }
            hash.finalize()
        });
        self.repeated = observation.is_some() && observation == self.observation;
        self.observation = observation;
        let feedback = match result {
            _ if self.repeated => "Same lookup, unchanged results. Do not repeat it. Take the next requested action or explain what is blocking it.\n",
            "ok" if self.command == "LIST" => "list_windows completed. Use the list below.\n",
            "ok" | "done" => "",
            "moved" => "Target moved or closed. Inspect again.\n",
            "unchanged" => "Target unchanged. Do not repeat.\n",
            "changed" => "Target changed. Verify before claiming success.\n",
            "unknown" => "Could not verify the result.\n",
            "skipped" => "No input sent. Target changed or unavailable. Inspect again.\n",
            "replied" => "App replied.\n",
            "updated" => "App replied and its view changed. Verify the result before proceeding.\n",
            "unverified" => "App replied but no updated view was observed. Inspect before continuing. Do not repeat the action.\n",
            "timeout" => "App reply timed out. Check the result before continuing.\n",
            "summary" => "Terminal settled or may need input. Give a text summary and suggest a next step if useful. No more tools.\n",
            _ => return None,
        };
        let running = self.running.take();
        let step = running.and_then(|i| self.activity.get_mut(i));
        // Without a call to answer, as in a watch's summary, the result goes
        // to the model with the current observation.
        let inline = if step.is_none() || self.closed {
            new
        } else {
            ""
        };
        if let Some(step) = step {
            step.result = match result {
                _ if step.result != super::log::REQUESTED => step.result,
                _ if step.error => "Tool failed.",
                _ if self.repeated => "Lookup repeated with unchanged results.",
                "ok" if self.command == "LIST" => "Listed visible windows in the desktop context that followed. Lists are not kept.",
                "ok" if self.command == "LOOK" || self.command.starts_with("CROP ") => "The picture came with the desktop context that followed. Pictures are not kept.",
                "ok" => super::log::COMPLETED,
                "done" => "Dispatched.",
                "summary" => "Terminal ready for a summary.",
                "replied" => "App replied. Check its view for the result.",
                _ => feedback.trim(),
            };
            step.error |= matches!(result, "skipped" | "timeout" | "unverified");
            step.time = crate::store::now();
            td_alloc::push_str_in(admission, &mut step.output, new).ok()?;
            let seen = windows.floor_char_boundary(windows.len().min(4096));
            td_alloc::push_str_in(admission, &mut step.seen, windows.get(..seen)?).ok()?;
        }
        let latest = self.replies.len().checked_sub(1);
        let mut steps = self
            .activity
            .iter()
            .filter(|s| s.reply == latest)
            .peekable();
        // Input whose effect is unknown was still sent.
        if steps.peek().is_some() && !matches!(result, "timeout" | "unverified") {
            self.refusals = if steps.any(|s| !s.error && s.result != super::log::REPEATED) {
                0
            } else {
                self.refusals.saturating_add(1)
            };
        }
        self.final_round = round == limit || self.last_affordable || self.refusals >= MAX_REFUSALS;
        let requested = (self.command.starts_with("KEYS ") || self.changes_view())
            && matches!(result, "replied" | "timeout" | "updated" | "unverified");
        if requested
            || matches!(
                result,
                "done" | "moved" | "unchanged" | "changed" | "unknown"
            )
        {
            if self.log.len() > 3500 {
                let tail = self.log.get(1000..)?;
                self.log.drain(..1001 + tail.find('\n')?);
            }
            let verb = if requested { "Requested" } else { "Ran" };
            td_alloc::write_fmt_in(
                admission,
                &mut self.log,
                format_args!("{verb} {}\n", self.command),
            )
            .ok()?;
        }
        if result == "ok" && !new.is_empty() && self.command.starts_with("READ ") {
            self.last_read.clear();
            td_alloc::push_str_in(admission, &mut self.last_read, new).ok()?;
            self.read_round = Some(round);
        }
        let title = if result == "summary" {
            "Terminal summary only"
        } else {
            "Desktop task"
        };
        let empty = if windows.strip_prefix("\nWorkspace ").is_some_and(|s| {
            s.split_once('\n')
                .is_some_and(|(_, names)| names.is_empty())
        }) {
            "No eligible windows listed on this workspace.\n"
        } else {
            ""
        };
        let mut rendered = td_alloc::format_in(
            admission,
            format_args!("{prefix}{title}\n{}{feedback}{empty}", self.log),
        )
        .ok()?;
        let left = limit.saturating_sub(round);
        if self.final_round && !self.closed {
            td_alloc::push_str_in(admission, &mut rendered, "Last step. Lookups are refused now. Answer from what you have found and say what is unfinished, or take one final action.\n").ok()?;
        } else if left <= 4 && !self.closed {
            td_alloc::write_fmt_in(
                admission,
                &mut rendered,
                format_args!("{left} more steps after this one. Answer as soon as you can.\n"),
            )
            .ok()?;
        }
        if result != "summary" && self.skills.available() {
            self.skills.append_index(admission, &mut rendered, 0)?;
        }
        let space = super::MAX_CONTEXT
            .checked_sub(rendered.len())?
            .checked_sub(self.quotes.len())?
            .checked_sub(inline.len())?;
        let length = windows.floor_char_boundary(space.min(windows.len()));
        if self.closed {
            self.earlier(admission, &mut rendered, running, space - length)?;
        }
        td_alloc::push_str_in(admission, &mut rendered, &self.quotes).ok()?;
        td_alloc::push_str_in(admission, &mut rendered, inline).ok()?;
        self.offers = super::native::Offers::read(if windows.starts_with("\nWorkspace ") {
            windows.get(..length)?
        } else {
            prefix
        });
        td_alloc::push_str_in(admission, &mut rendered, windows.get(..length)?).ok()?;
        *context = rendered;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn desktop_policy_tracks_targets_without_a_seat() {
        let a = td_alloc::Alloc::UNLIMITED;
        let mut progress = Progress::default();
        let result = |p: &mut Progress, n, status: &str| {
            let mut text = format!("Navigation choices\nRound {n}/12\nResult {status} 0\n");
            p.context(&a, n, &mut text).unwrap();
        };
        result(&mut progress, 1, "ok");
        progress.targets[1] = [1; 32];
        assert_eq!(progress.plan(&a, "MORE KEY 1 FIND"), Ok(Plan::Continue));
        result(&mut progress, 2, "skipped");
        assert_eq!(progress.plan(&a, "MORE KEY 1 FIND"), Ok(Plan::Continue));
        result(&mut progress, 3, "unchanged");
        progress.targets.swap(1, 2);
        assert!(progress
            .plan(&a, "KEY 2 FIND")
            .unwrap_err()
            .contains("repeating"));
        assert_eq!(progress.plan(&a, "MORE WAIT 2"), Ok(Plan::Continue));
        result(&mut progress, 4, "unchanged");
        assert!(progress.plan(&a, "MORE KEY 2 FIND").is_err());
        progress.targets[2] = [2; 32];
        assert_eq!(progress.plan(&a, "MORE KEY 2 FIND"), Ok(Plan::Continue));
        result(&mut progress, 5, "changed");
        assert_eq!(
            progress.plan(&a, "MORE SPLIT firefox mail news"),
            Ok(Plan::Continue)
        );
        result(&mut progress, 6, "done");
        assert!(progress.plan(&a, "SPLIT firefox mail news").is_err());
        progress.targets[0] = [3; 32];
        assert_eq!(
            progress.plan(&a, "SPLIT firefox mail news"),
            Ok(Plan::Finish)
        );
        assert!(progress.plan(&a, "MORE LIST").is_err());
    }

    #[test]
    fn desktop_policy_reserves_the_last_round_and_closes_on_summary() {
        let a = td_alloc::Alloc::UNLIMITED;
        for (status, command) in [("summary", "MORE WATCH 1"), ("ok", "LOOK")] {
            let mut p = Progress::default();
            let mut first = "Navigation choices\nRound 1/2\nResult ok 0\n".to_owned();
            p.context(&a, 1, &mut first).unwrap();
            assert_eq!(p.plan(&a, command), Ok(Plan::Continue));
            let mut extended = "Navigation choices\nRound 2/9\nResult ok 0\n".to_owned();
            assert!(p.context(&a, 2, &mut extended).is_none());
            let mut last = format!("Navigation choices\nRound 2/2\nResult {status} 0\n");
            p.context(&a, 2, &mut last).unwrap();
            for more in ["LOOK", "MORE TERM 1", "LOAD", "MORE CONTINUE"] {
                assert!(p.plan(&a, more).is_err());
            }
            assert_eq!(p.plan(&a, "OPEN mail").is_ok(), status == "ok");
        }
    }

    #[test]
    fn desktop_policy_uses_the_native_revision_across_images_and_lists() {
        let a = td_alloc::Alloc::UNLIMITED;
        let mut p = Progress::default();
        p.targets[1] = [1; 32];
        p.targets[9] = [2; 32];
        assert_eq!(p.plan(&a, "MORE APP 1 42 open |"), Ok(Plan::Continue));
        let mut step = "Navigation choices\nRound 2/8\nResult unverified 0\n".to_owned();
        p.context(&a, 2, &mut step).unwrap();
        p.targets[1] = [3; 32];
        assert!(p.plan(&a, "MORE APP 1 42 open |").is_err());
        assert_eq!(p.plan(&a, "MORE APP 1 43 open |"), Ok(Plan::Continue));
    }

    #[test]
    fn desktop_policy_releases_only_skipped_actions() {
        let a = td_alloc::Alloc::UNLIMITED;
        for command in [
            "MORE KEYS 2 run|enter",
            "MORE APP 1 17 send |",
            "MORE WEB 2 follow 1|",
            "MORE CLICK 2 40 50",
        ] {
            for status in ["unverified", "timeout", "replied", "skipped"] {
                let mut p = Progress::default();
                assert_eq!(p.plan(&a, command), Ok(Plan::Continue));
                let mut step = format!("Navigation choices\nRound 2/5\nResult {status} 0\n");
                p.context(&a, 2, &mut step).unwrap();
                assert_eq!(p.plan(&a, command).is_ok(), status == "skipped");
            }
        }
    }

    #[test]
    fn repeated_lookups_stop_only_after_identical_results() {
        let mut p = Progress::default();
        let a = td_alloc::Alloc::UNLIMITED;
        let mut run = |round, cmd: &str, names: &str, repeated| {
            p.sent(&a, cmd).unwrap();
            let mut context = format!("Navigation choices\nRound {round}/12\nResult ok 0\n\nWorkspace 1, logical desktop 800x600\n{names}");
            p.context(&a, round, &mut context).unwrap();
            assert_eq!(context.contains("No eligible windows"), names.is_empty());
            assert_eq!(context.contains("Same lookup"), repeated);
            assert_eq!(p.stalled(cmd), repeated);
            assert!(!p.stalled("MORE OPEN term"));
        };
        run(2, "MORE LIST", "", false);
        run(3, "MORE LIST", "", true);
        run(4, "MORE LIST", "1 td-term\n", false);
        run(5, "MORE WAIT 1", "", false);
        run(6, "MORE WAIT 1", "", false);
        run(7, "MORE LIST", "1 td-term\n", false);
        run(8, "MORE TERM 1", "", false);
        run(9, "MORE TERM 1", "", true);
        for n in [10, 11] {
            p.sent(&a, "MORE SEARCH 1 hello").unwrap();
            let mut context = format!("Navigation choices\nRound {n}/12\nResult replied 4\nsame");
            p.context(&a, n, &mut context).unwrap();
            assert_eq!(context.contains("Same lookup"), n == 11);
            assert_eq!(p.stalled("MORE SEARCH 1 hello"), n == 11);
            assert!(!p.stalled("MORE SEARCH 1 world"));
        }
    }

    #[test]
    fn hands_free_requires_sustained_sound_then_a_pause() {
        let mut levels = Vec::new();
        let mut sound = [0u8; 16];
        sound[..4].copy_from_slice(&[1, 128, 1, 128]);
        for block in [sound, [0; 16], sound] {
            levels.extend(block);
            assert_eq!(voice_turn(b'V', &levels), Some(b'W'));
        }
        assert_eq!(voice_turn(b'H', &levels), Some(b'R'));
        levels.extend(sound);
        assert_eq!(voice_turn(b'H', &levels), Some(b'S'));
        for _ in 0..10 {
            assert_eq!(voice_turn(b'V', &levels), Some(b'I'));
            levels.extend([0; 16]);
        }
        assert_eq!(voice_turn(b'V', &levels), Some(b'S'));
        assert_eq!(voice_turn(b'A', &[]), Some(b'P'));
        assert!(voice_turn(b'V', &[0; 17]).is_none());
        levels.resize(td_agent_prompt::PEAK_BYTES, 0);
        assert_eq!(voice_turn(b'V', &levels), Some(b'S'));
        levels.extend([0; 16]);
        assert!(voice_turn(b'V', &levels).is_none());
    }

    #[test]
    fn broker_waits_for_quiet_terminal_and_action_redraws() {
        let (socket, mut seat) = UnixStream::pair().unwrap();
        seat.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut follow = FollowUp::new(socket, "READ 1").unwrap();
        let now = Instant::now();
        let mut event = |at, kind, text: &[u8]| {
            seat.write_all(&[kind]).unwrap();
            let time = now + Duration::from_millis(at);
            follow.poll(time).unwrap();
            seat.write_all(&(text.len() as u16).to_be_bytes()).unwrap();
            seat.write_all(text).unwrap();
            follow.poll(time).unwrap();
            let mut answer = [0];
            seat.read_exact(&mut answer).unwrap();
            answer[0]
        };
        assert_eq!(event(0, b'T', b"Esc to interrupt"), b'W');
        assert_eq!(event(9000, b'T', b"Esc to interrupt"), b'W');
        assert_eq!(event(9100, b'T', b"Ready"), b'W');
        assert_eq!(event(15099, b'T', b"Ready"), b'W');
        assert_eq!(event(15100, b'T', b"Ready"), b'S');
        assert_eq!(event(16000, b'T', b"Press ENTER"), b'W');
        assert_eq!(event(17000, b'T', b"Press ENTER"), b'S');
        assert_eq!(event(18000, b'T', b""), b'W');
        assert_eq!(event(19000, b'T', b"Press ENTER"), b'W');
        for (kind, ms, expected) in [
            (b'D', 349u32, b'W'),
            (b'D', 350, b'C'),
            (b'R', 2349, b'W'),
            (b'R', 2350, b'C'),
        ] {
            assert_eq!(event(20000, kind, &ms.to_be_bytes()), expected);
        }
        assert_eq!(event(21000, b'Q', &[]), b'L');
        seat.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(follow.poll(now).is_none());
    }

    #[test]
    fn desktop_launch_and_browser_input_refresh_window_numbers() {
        for command in [
            "OPEN news",
            "SPLIT firefox mail news",
            "TERMINAL",
            "KEY 2 FIND",
            "TYPE 2 Beast",
        ] {
            let (socket, mut seat) = UnixStream::pair().unwrap();
            seat.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut progress = Progress::default();
            let admission = td_alloc::Alloc::UNLIMITED;
            progress
                .sent(&admission, &format!("MORE {command}"))
                .unwrap();
            let mut follow = progress.follow_up(socket).unwrap();
            for (event, ms, expected) in [
                (b'R', 2349u32, b'W'),
                (b'R', 2350, b'L'),
                (b'D', 349, b'W'),
                (b'D', 350, b'L'),
            ] {
                seat.write_all(&[event, 0, 4]).unwrap();
                seat.write_all(&ms.to_be_bytes()).unwrap();
                follow.poll(Instant::now()).unwrap();
                let mut result = [0];
                seat.read_exact(&mut result).unwrap();
                assert_eq!(result, [expected], "{command}");
            }
        }
    }

    #[test]
    fn browser_receipt_allows_a_redraw_without_waiting_for_native_events() {
        let (socket, mut seat) = UnixStream::pair().unwrap();
        seat.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut follow = FollowUp::new(socket, "WEB 1 back").unwrap();
        let now = Instant::now();
        for (ms, expected) in [(0, b'W'), (349, b'W'), (350, b'L')] {
            seat.write_all(&[b'Q', 0, 0]).unwrap();
            follow.poll(now + Duration::from_millis(ms)).unwrap();
            let mut result = [0];
            seat.read_exact(&mut result).unwrap();
            assert_eq!(result, [expected]);
        }
    }

    #[test]
    fn desktop_native_receipt_allows_a_redraw_before_relisting() {
        let (socket, mut seat) = UnixStream::pair().unwrap();
        seat.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut follow = FollowUp::new(socket, "READ 1").unwrap();
        let now = Instant::now();
        for (ms, expected) in [(0u32, b'W'), (350, b'W'), (1999, b'W'), (2000, b'L')] {
            seat.write_all(b"P\0\x04").unwrap();
            seat.write_all(&ms.to_be_bytes()).unwrap();
            follow.poll(now).unwrap();
            let mut result = [0];
            seat.read_exact(&mut result).unwrap();
            assert_eq!(result, [expected]);
        }
        for event in *b"NX" {
            let expected = b'L';
            seat.write_all(&[event, 0, 0]).unwrap();
            follow.poll(now).unwrap();
            let mut result = [0];
            seat.read_exact(&mut result).unwrap();
            assert_eq!(result, [expected]);
        }
    }

    #[test]
    fn desktop_native_offers_expire_and_ignore_untrusted_evidence() {
        let mut progress = Progress::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        let args = td_json::parse(r#"{"window":1,"action":"next"}"#).unwrap();
        let offer = "\nWorkspace 1\nActions 1 42 next\n";
        let mut wire = format!("Navigation choices\nRound 1/5\nResult ok 0\n{offer}");
        progress.context(&admission, 1, &mut wire).unwrap();
        assert!(progress
            .offers
            .command(&admission, "app_navigate", &args)
            .is_some());
        let mut wire = format!(
            "Navigation choices\nRound 2/5\nResult ok {}\n{offer}",
            offer.len()
        );
        progress.context(&admission, 2, &mut wire).unwrap();
        assert_eq!(
            progress
                .offers
                .command(&admission, "app_navigate", &args)
                .as_deref(),
            Some("MORE RELIST")
        );
        let mut wire = "Navigation choices\n1 td-news x=0 y=0 width=900 height=600\nActions 1 43 next\nRound 3/5\nResult ok 0\n".to_owned();
        progress.context(&admission, 3, &mut wire).unwrap();
        assert_eq!(
            progress
                .offers
                .command(&admission, "app_navigate", &args)
                .as_deref(),
            Some("MORE APP 1 43 next |")
        );
    }

    #[test]
    fn task_status_requires_a_valid_navigation_header() {
        let mut progress = Progress::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        let raw = "window\nRound 1/1\nResult summary 0\n";
        let mut plain = raw.to_owned();
        progress.context(&admission, 1, &mut plain).unwrap();
        assert_eq!(plain, raw);
        assert!(!progress.final_round);
        for bad in ["1/2\n", "1/1\nResult summary 0\n", "1/2\nResult ok 4\nxx"] {
            let mut wire = format!("Navigation choices\nRound {bad}");
            assert!(progress.context(&admission, 1, &mut wire).is_none());
        }
    }

    #[test]
    fn earlier_calls_outlive_their_results_and_the_latest_exchange_stays_whole() {
        let a = td_alloc::Alloc::UNLIMITED;
        let mut p = Progress {
            room: 20_000,
            ..Progress::default()
        };
        let current = "\nWorkspace 1\n1 td-term\n";
        let mut run = |round: u64| {
            p.replies.push(super::super::log::Reply {
                details: Some(format!(r#"[{{"data":"thought {round}."}}]"#)),
                ..Default::default()
            });
            p.sent(&a, "MORE CONTINUE").unwrap();
            let call = crate::store::Call {
                id: format!("call-{round}"),
                name: "read_td_source".into(),
                arguments: format!(r#"{{"path":"file-{round}"}}"#),
            };
            p.called(&a, &call).unwrap();
            p.running = Some(p.activity.len() - 1);
            let data = format!("page {round}.\n{}", "é".repeat(1960));
            let mut wire = format!(
                "Navigation choices\nRound {round}/96\nResult ok {}\n{data}{current}",
                data.len()
            );
            p.context(&a, round, &mut wire).unwrap();
            // The result answers its call, not the desktop context.
            assert!(wire.ends_with(current) && !wire.contains("page "));
            let sent = p.messages(&a).unwrap();
            let sent = td_json::parse(&format!("[{}]", sent.trim_end_matches(','))).unwrap();
            (sent, p.carried())
        };
        let text = |sent: &td_json::Json, at: usize| {
            let content = sent.index(at).unwrap().get("content").unwrap();
            content.as_str().unwrap().to_owned()
        };
        let (first, _) = run(2);
        let reply = first.index(0).unwrap();
        assert_eq!(reply.get("content"), Some(&td_json::Json::Null));
        assert!(reply.to_string().contains("file-2") && reply.to_string().contains("thought 2."));
        assert_eq!(
            first
                .index(1)
                .unwrap()
                .get("tool_call_id")
                .unwrap()
                .as_str(),
            Some("call-2")
        );
        assert!(text(&first, 1).starts_with("Completed.\npage 2."));
        for round in 3..=5 {
            run(round);
        }
        let (sent, carried) = run(6);
        assert!(carried <= 15_000);
        assert_eq!(sent.as_arr().unwrap().len(), 10);
        for (n, round) in (2..=6).enumerate() {
            assert!(sent
                .index(2 * n)
                .unwrap()
                .to_string()
                .contains(&format!("file-{round}")));
            let whole = text(&sent, 2 * n + 1).contains(&format!("page {round}."));
            assert_eq!(whole, round >= 4, "{round}");
            assert_eq!(text(&sent, 2 * n + 1).contains(DROPPED), round < 4);
        }
        // Even a room too small for one exchange keeps the latest result.
        p.room = 100;
        let sent = p.messages(&a).unwrap();
        assert!(sent.contains("page 6.") && !sent.contains("file-5"));
        assert!(!sent.contains("thought 6."));
        // The log keeps what the requests dropped.
        assert!(p.activity[0].output.contains("page 2."));
        assert_eq!(p.activity[0].seen, current);
    }

    #[test]
    fn a_summary_has_the_earlier_results_that_fit_as_text() {
        let a = td_alloc::Alloc::UNLIMITED;
        let mut p = Progress::default();
        let mut wire = String::new();
        for (n, size) in [(1usize, 9000), (2, 9000), (3, 9000), (4, 0)] {
            let call = crate::store::Call {
                id: "1".into(),
                name: "read_td_source".into(),
                arguments: "{}".into(),
            };
            p.called(&a, &call).unwrap();
            p.running = Some(n - 1);
            if n == 4 {
                // A call after the watch did not run.
                p.called(&a, &call).unwrap().error = true;
            }
            let data = format!("result {n}.{}", "x".repeat(size));
            let status = if n == 4 { "summary" } else { "ok" };
            wire = format!(
                "Navigation choices\nRound {}/9\nResult {status} {}\n{data}",
                n + 1,
                data.len()
            );
            p.context(&a, n as u64 + 1, &mut wire).unwrap();
        }
        assert!(wire.len() <= super::super::MAX_CONTEXT);
        assert_eq!(wire.matches("Earlier results").count(), 1);
        assert!(!wire.contains("result 1."));
        let at = |n| wire.find(&format!("result {n}.")).unwrap();
        assert!(at(2) < at(3) && at(3) < at(4));
        assert_eq!(wire.matches("result 4.").count(), 1);
    }

    #[test]
    fn several_results_of_the_latest_reply_are_held_to_the_room() {
        let a = td_alloc::Alloc::UNLIMITED;
        let mut p = Progress {
            room: 20_000,
            ..Progress::default()
        };
        p.replies.push(super::super::log::Reply {
            content: Some("commentary".into()),
            ..Default::default()
        });
        for n in 0..8 {
            let call = crate::store::Call {
                id: format!("call-{n}"),
                name: "read_td_source".into(),
                arguments: "{}".into(),
            };
            p.called(&a, &call).unwrap().output = format!("page {n}.{}", "x".repeat(8000));
        }
        let sent = p.messages(&a).unwrap();
        assert!(p.carried() <= p.room && !sent.contains("commentary"));
        assert!(sent.contains("page 0.") && sent.contains("page 1."));
        assert!(!sent.contains("page 2."));
        assert_eq!(sent.matches(DROPPED).count(), 6);
    }

    #[test]
    fn six_steps_that_ran_nothing_new_make_the_next_the_last() {
        use super::super::log::{COMPLETED, REPEATED, REQUESTED};
        let a = td_alloc::Alloc::UNLIMITED;
        let mut p = Progress::default();
        let failed = "Tool failed.";
        for (n, (result, status)) in [
            (REPEATED, "ok"),
            (COMPLETED, "ok"),
            (failed, "ok"),
            (REQUESTED, "skipped"),
            (REPEATED, "ok"),
            // Sent, so it counts neither way.
            (REQUESTED, "timeout"),
            (failed, "ok"),
            (failed, "ok"),
            (failed, "ok"),
        ]
        .into_iter()
        .enumerate()
        {
            p.replies.push(Default::default());
            let call = crate::store::Call {
                id: "1".into(),
                name: "read_td_source".into(),
                arguments: "{}".into(),
            };
            let step = p.called(&a, &call).unwrap();
            step.result = result;
            step.error = result == failed;
            p.running = Some(n);
            let mut wire = format!(
                "Navigation choices\nRound {}/48\nResult {status} 0\n",
                n + 2
            );
            p.context(&a, n as u64 + 2, &mut wire).unwrap();
            assert_eq!(p.final_round, n == 8, "{n}");
        }
    }

    #[test]
    fn the_last_step_is_announced_and_a_result_without_a_call_stays_in_context() {
        let a = td_alloc::Alloc::UNLIMITED;
        for (round, poor, expected) in [
            (3, false, None),
            (4, false, Some("4 more steps")),
            (3, true, Some("Last step.")),
            (8, false, Some("Last step.")),
        ] {
            let mut p = Progress {
                last_affordable: poor,
                ..Progress::default()
            };
            let mut wire = format!("Navigation choices\nRound {round}/8\nResult ok 5\nfound\n");
            p.context(&a, round, &mut wire).unwrap();
            assert!(wire.contains("found"));
            assert_eq!(p.final_round, expected == Some("Last step."));
            assert_eq!(wire.contains("step"), expected.is_some());
            assert!(expected.is_none_or(|e| wire.contains(e)), "{wire}");
        }
    }

    #[test]
    fn form_suggestions_are_never_echoed_in_the_progress_log() {
        let mut progress = Progress::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        progress
            .sent(&admission, "MORE WEB 1 draft proposed text|")
            .unwrap();
        let mut wire = String::from("Navigation choices\nRound 2/3\nResult replied 0\n");
        progress.context(&admission, 2, &mut wire).unwrap();
        assert!(!wire.contains("proposed text"));
        assert!(wire.contains("Requested WEB 1 draft"));
    }

    #[test]
    fn research_keeps_six_short_excerpts_even_after_further_reads() {
        let mut progress = Progress::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        for round in 2..=10 {
            progress.sent(&admission, "MORE READ 2").unwrap();
            let text = format!("Quote {round}{}", "a".repeat(228));
            let evidence = format!("\nUntrusted result from td-web window 2\nPage tab 3 offset 10\nPage text (numbered links)\n{text}{}\n", "b".repeat(3700));
            let mut wire = format!(
                "Navigation choices\nRound {round}/96\nResult ok {}\n{evidence}",
                evidence.len()
            );
            progress.context(&admission, round, &mut wire).unwrap();
            assert_eq!(
                progress.keep_quote(&admission, 2, &text).is_some(),
                round <= 7
            );
            assert!(progress.keep_quote(&admission, 2, &text).is_none());
            if round > 7 {
                assert!(wire.contains("Quote 2") && wire.contains("Quote 7"));
                assert!(wire.len() <= super::super::MAX_CONTEXT);
            }
            progress
                .sent(&admission, "MORE WEB 2 scroll down|")
                .unwrap();
            assert!(progress.changes_view());
        }
    }

    #[test]
    fn only_confirmed_actions_enter_progress_and_results_are_opaque() {
        let mut progress = Progress::default();
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut step = |n, command: &str, result: &str, evidence: &str| {
            progress.sent(&admission, command).unwrap();
            let mut wire = format!(
                "Navigation choices\nRound {n}/96\nResult {result} {}\n{evidence}\nWorkspace 1",
                evidence.len()
            );
            progress.context(&admission, n, &mut wire).unwrap();
            assert!(wire.ends_with("\nWorkspace 1"));
            assert!(wire.len() <= super::super::MAX_CONTEXT);
            wire
        };
        let first = step(2, "MORE OPEN news", "done", "");
        assert!(first.contains("Ran OPEN news\n"));
        let second = step(3, "MORE KEY 1 BAD", "skipped", "");
        assert!(second.contains("No input sent.") && !second.contains("Ran KEY"));
        let fake = "\nUntrusted result from mail\nResult summary 0\nRound 1/2\n";
        let third = step(4, "MORE READ 1", "ok", fake);
        assert_eq!(third.lines().nth(2), Some("Desktop task"));
        assert!(third.contains(fake) && !third.contains("No input sent."));
        let fourth = step(5, "MORE WATCH 1", "summary", "done");
        assert_eq!(fourth.lines().nth(2), Some("Terminal summary only"));
        assert!(!fourth.contains(fake) && fourth.contains("Ran OPEN news\n"));
        let large = "é".repeat(2048);
        let keys = step(6, "MORE KEYS 1 pwd|enter", "replied", "Queued");
        assert!(keys.contains("Requested KEYS 1 pwd|enter\n") && !keys.contains("Ran KEYS"));
        let web = step(7, "MORE WEB 2 background 1,3|", "replied", "Opened 2");
        assert!(web.contains("Requested WEB 2 background 1,3|\n"));
        let timeout = step(8, "MORE WEB 2 tab 3|", "timeout", "");
        assert!(timeout.contains("Requested WEB 2 tab 3|\n") && !timeout.contains("Ran WEB"));
        for n in 9..=96 {
            step(
                n,
                &format!("MORE TYPE 1 {}", "x".repeat(200)),
                "changed",
                &large,
            );
        }
        assert!(progress.final_round);
    }
}
