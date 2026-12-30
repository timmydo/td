//! `run_command`: a shell command run as the person, decided as a command
//! in an unconfined workspace is (DESIGN.md §8, §11). The classifier
//! judges it, and what it does not allow is the person's to answer in the
//! prompt, where the compositor takes the key.
use super::Instructions;
use crate::classifier::{self, Fast, Outcome, Stages};
use crate::client::Failure;
use crate::config::{Client, Mode};
use crate::key::Secret;
use crate::rules::{self, Scope, Sourced, Verdict as Ruling};
use std::cell::Cell;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use td_agent_prompt::{Verdict, APPROVAL_SECONDS, QUESTION, RUN_SECONDS, VOICE, WHY};
use td_alloc::Alloc;
use td_json::Json;

/// What `run_command` says of a call that ran nothing.
pub(super) const NOT_RUN: &str = "\nUntrusted command result\nNot run: ";
/// The bytes of a stage's request a round reserves for.
const ROOM: u64 = 64 * 1024;
/// The bytes of a command's output the model gets of each end.
const SHOWN: usize = 3500;
const NO_ROOM: &str = "a spending limit leaves no room to ask the classifier";
const REFUSED: &str =
    "the person refused it. Do not try it again or another way. Ask them what they want instead.";

/// The command of a call's arguments.
pub(super) fn parse(args: &Json) -> Option<&str> {
    let command = args.get("command")?.as_str()?;
    (args.as_obj()?.len() == 1
        && command.len() < QUESTION
        && !command.contains('\0')
        && !command.trim().is_empty())
    .then_some(command)
}

/// What decides a task's commands, taken as its round starts.
pub(super) struct Judge {
    client: Client,
    mode: Mode,
    /// What the ledger holds for the classifier, none without room under
    /// a limit.
    pub(super) room: Option<u64>,
    stages: Result<Stages, String>,
}

impl Judge {
    pub(super) fn new(client: &Client, mode: Mode, models: &crate::models::Models) -> Self {
        let find = |key: &str, id: &str| {
            let model = models
                .find(id)
                .ok_or_else(|| models.missing_model_message(id, key))?;
            if client.limits.any() && model.pricing.is_none() {
                return Err(format!("no price is known for {id}"));
            }
            Ok(Some(model.clone()))
        };
        Self {
            client: client.clone(),
            mode,
            room: None,
            stages: Stages::find(client, find),
        }
    }

    /// The most asking the classifier once may cost.
    pub(super) fn most(&self) -> u64 {
        self.stages.as_ref().map_or(0, |stages| stages.most(ROOM))
    }
}

/// One round's request, as the classifier and the person are asked of it.
pub(super) struct Asked<'a> {
    pub endpoint: &'a Path,
    pub id: [u8; 8],
    pub root: &'a Path,
    pub judge: &'a Judge,
    pub key: &'a Secret,
    /// The most the task may spend.
    pub limit: Option<u64>,
    pub model: &'a str,
    /// The person's messages, oldest first, and the answers between them.
    pub human: Vec<String>,
    pub answers: String,
    /// What the classifier was charged.
    pub spent: &'a Cell<u64>,
    /// The recording of a request that was spoken.
    pub clip: Option<Clip<'a>>,
}

/// A spoken request's recording, and what its round sends with.
pub(super) struct Clip<'a> {
    pub request: &'a super::Request,
    pub audio: &'a str,
    pub url: &'a str,
    pub fields: &'a [(&'a str, &'a str)],
    pub keys: &'a [String],
}

impl Clip<'_> {
    /// What was said, from a request that has only the recording, and
    /// what asking cost.
    fn words(
        &self,
        admission: &Alloc,
        active: &impl Fn() -> bool,
    ) -> (Result<String, &'static str>, u64) {
        let failed = "the spoken request could not be put in words for the classifier";
        let request = self.request;
        let Some(body) = super::caption_body(admission, request, request.least_output, self.audio)
        else {
            return (Err(failed), 0);
        };
        let stream = td_fetch_client::post_stream(
            self.url,
            self.fields,
            body.as_bytes(),
            Some(crate::client::MAX_STREAM),
        );
        let most = request.hearing();
        match super::completion(admission, stream, |_| active()) {
            Ok(mut answer) => {
                super::scrub(&mut answer, self.keys);
                let cost = answer.usage.map_or(most, |u| {
                    u.cost.unwrap_or_else(|| request.price.charge(&u.tokens))
                });
                let words = spoken(admission, &answer.finish, answer.content.as_deref());
                (words.ok_or(failed), cost)
            }
            Err(Failure::Stop { .. } | Failure::RateLimited { .. }) => (Err(failed), 0),
            Err(Failure::Retryable { usage, .. } | Failure::Interrupted { usage }) => {
                let cost = usage.map_or(most, |u| {
                    u.cost.unwrap_or_else(|| request.price.charge(&u.tokens))
                });
                (Err(failed), cost)
            }
        }
    }
}

/// A whole transcript on one line, or none with a character that hides.
/// The classifier alone reads it, so it need not be ASCII.
fn spoken(admission: &Alloc, finish: &str, content: Option<&str>) -> Option<String> {
    let content = content.filter(|text| finish == "stop" && text.len() <= QUESTION)?;
    let mut words = String::new();
    for word in content.split_whitespace() {
        if !words.is_empty() {
            td_alloc::push_str_in(admission, &mut words, " ").ok()?;
        }
        td_alloc::push_str_in(admission, &mut words, word).ok()?;
    }
    (!words.is_empty() && words != VOICE && !words.chars().any(crate::tools::hidden))
        .then_some(words)
}

impl Asked<'_> {
    /// The person's rules for every workspace, and why they are unread.
    fn rules(&self) -> (Vec<Sourced>, Vec<(String, String)>) {
        let read = crate::store::StateDir::at(self.root.to_path_buf())
            .load_rules()
            .and_then(|text| rules::parse_policy(&text));
        match read {
            Ok(policy) => {
                let everywhere = policy
                    .rules
                    .into_iter()
                    .filter(|one| one.scope == Scope::Everywhere)
                    .map(|one| Sourced {
                        rule: one.rule,
                        from: "your rules for every workspace".into(),
                    });
                (everywhere.collect(), Vec::new())
            }
            Err(why) => (Vec::new(), vec![("your rules".into(), why)]),
        }
    }

    fn ruling(&self, command: &str) -> Ruling {
        let (rules, unread) = self.rules();
        rules::judge(&rules, &unread, "shell", Some(command), true)
    }

    /// Why a command is the person's with the classifier not asked.
    fn unasked(&self) -> Option<String> {
        if self.mode_is_ask() {
            return Some("td-agent's mode is ask".into());
        }
        self.judge.stages.as_ref().err().cloned()
    }

    /// Whether `cost` more fits what the round holds for the classifier and
    /// what the task has left.
    fn fits(&self, cost: u64, left: u64) -> bool {
        self.judge
            .room
            .is_some_and(|room| cost <= room.min(left).saturating_sub(self.spent.get()))
    }

    /// The person's messages, a spoken request by its words, and what they
    /// were answered. A goal a model wrote is not one of them.
    fn said(
        &self,
        (admission, instructions): (&Alloc, &Instructions),
        left: u64,
        active: &impl Fn() -> bool,
    ) -> Result<(Vec<String>, String), &'static str> {
        let mut answers = self.answers.clone();
        let mut human = Vec::new();
        for text in &self.human {
            let written = crate::tasks::by_model(self.root, text)
                .map_err(|_| "the desktop tasks could not be read")?;
            if written {
                answers.push_str(text);
                answers.push('\n');
            } else {
                human.push(text.clone());
            }
        }
        if human.last() != self.human.last() {
            return Err("td-agent wrote this goal itself, so it is not your request");
        }
        if let Some(last) = human.last_mut().filter(|text| *text == VOICE) {
            let clip = self
                .clip
                .as_ref()
                .ok_or("the spoken request's recording is gone")?;
            let serial = u64::from_be_bytes(self.id);
            *last = instructions.heard(admission, serial, || {
                if !self.fits(clip.request.hearing(), left) {
                    return Err(NO_ROOM);
                }
                let (words, cost) = clip.words(admission, active);
                self.spent.set(self.spent.get().saturating_add(cost));
                words
            })?;
        }
        Ok((human, answers))
    }

    fn mode_is_ask(&self) -> bool {
        self.judge.mode == Mode::Ask
    }

    fn classify(
        &self,
        at: (&Alloc, &Instructions),
        command: &str,
        home: &Path,
        calls: &[(String, Option<String>)],
        left: u64,
        active: &impl Fn() -> bool,
    ) -> Outcome {
        let refused = |reason: String| Outcome {
            asked: false,
            allow: false,
            probabilities: None,
            reason,
        };
        let stages = match (&self.judge.stages, self.unasked()) {
            (Ok(stages), None) => stages.clone(),
            (_, Some(why)) => return refused(why),
            (Err(why), None) => return refused(why.clone()),
        };
        let spoken = self.human.last().is_some_and(|text| text == VOICE);
        let (human, answers) = match self.said(at, left, active) {
            Ok(said) => said,
            Err(why) => return refused(why.into()),
        };
        let prompts = match crate::prompts::Prompts::load(self.root) {
            Ok(prompts) => prompts,
            Err(why) => return refused(format!("your prompts could not be read: {why}")),
        };
        let call = crate::host::Call::Shell {
            command: command.into(),
            timeout_ms: None,
            workdir: Some(home.display().to_string()),
        };
        let source = classifier::Side {
            conversation: if spoken {
                "the desktop prompt, the last message put in words from its recording".into()
            } else {
                "the desktop prompt".into()
            },
            workspace: "none, unconfined".into(),
            remotes: Vec::new(),
            model: self.model.into(),
        };
        let mut pending = classifier::unconfined_call(&call, source, None);
        if !answers.is_empty() {
            pending.untrusted.push(("answers", answers));
        }
        if let Some(why) = classifier::unjudgeable(&pending) {
            return refused(why);
        }
        let (rules, _) = self.rules();
        let policy = Json::Obj(vec![
            ("mode".into(), Json::Str(self.judge.mode.word().into())),
            (
                "rules".into(),
                Json::Arr(
                    rules
                        .iter()
                        .map(|one| Json::Str(format!("{} ({})", one.rule.text(), one.from)))
                        .collect(),
                ),
            ),
        ]);
        let state = classifier::state(&human, policy, None, calls, &pending);
        let client = &self.judge.client;
        let requests = match stages.requests(client, &state, &prompts) {
            Ok(requests) => requests,
            Err(why) => return refused(why),
        };
        if !self.fits(requests.reserved(), left) {
            return refused(NO_ROOM.into());
        }
        let (sent, replied) = requests.send(client, self.key);
        let reasoning = requests.reasoning.reasoning(sent);
        let mut spent = reasoning.cost.0;
        let fast = match (&requests.jev, replied) {
            (Ok((_, jev)), Some(replied)) => {
                let fast = jev.fast(replied);
                spent = spent.saturating_add(fast.cost.0);
                fast.said
            }
            (Err(why), _) => Fast::Unavailable(why.clone()),
            (Ok(_), None) => Fast::Failed("it was not asked".into()),
        };
        self.spent.set(self.spent.get().saturating_add(spent));
        classifier::combine(
            &fast,
            client.jev_required,
            client.jev_threshold,
            &reasoning.said,
        )
    }

    /// Puts the command to the person, with why, and waits for their key.
    fn card(&self, command: &str, why: &str, active: &impl Fn() -> bool) -> Option<Verdict> {
        let mut field = [0; QUESTION + WHY];
        let (shown, reason) = field.split_at_mut_checked(QUESTION)?;
        shown
            .get_mut(..command.len())?
            .copy_from_slice(command.as_bytes());
        td_agent_prompt::display(reason, why.as_bytes());
        let mut stream = super::connect(self.endpoint, 25)?;
        stream.write_all(&self.id).ok()?;
        stream.write_all(&field).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .ok()?;
        let until = Instant::now() + Duration::from_secs(APPROVAL_SECONDS + 10);
        let mut byte = [0];
        while Instant::now() < until {
            match stream.read(&mut byte) {
                Ok(1) => return Verdict::parse(u8::from_be_bytes(byte)),
                Ok(_) => return None,
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => return None,
            }
            if !active() {
                return None;
            }
        }
        None
    }

    /// Decides the command and runs it when allowed. None is a task that
    /// ended meanwhile.
    pub(super) fn request(
        &self,
        admission: &Alloc,
        instructions: &Instructions,
        command: &str,
        active: &impl Fn() -> bool,
    ) -> Option<String> {
        let not_run =
            |why: &str| td_alloc::format_in(admission, format_args!("{NOT_RUN}{why}\n")).ok();
        let Some(home) = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .filter(|home| home.is_absolute() && home.is_dir())
        else {
            return not_run("the person has no home directory.");
        };
        let serial = u64::from_be_bytes(self.id);
        let calls = instructions.calls(admission, serial)?;
        let outcome = match self.ruling(command) {
            Ruling::Deny(why) => return not_run(&why),
            Ruling::Ask(why) => Err(why),
            Ruling::Allow(_) | Ruling::Table => {
                let left = instructions.left(serial, self.limit);
                let outcome = self.classify(
                    (admission, instructions),
                    command,
                    &home,
                    &calls,
                    left,
                    active,
                );
                instructions.charged(serial, self.spent.get());
                if outcome.allow {
                    Ok(())
                } else {
                    Err(outcome.why())
                }
            }
        };
        if !active() {
            return None;
        }
        let allowed = match outcome {
            Ok(()) => "the classifier",
            Err(why) => {
                let why = format!("Asked because {}", crate::tools::visible(&why));
                instructions.lengthen(serial, Duration::from_secs(APPROVAL_SECONDS + 120));
                match self.card(command, &why, active) {
                    Some(Verdict::Run) => "the person",
                    Some(Verdict::Refused) => return not_run(REFUSED),
                    Some(Verdict::Unanswered) => {
                        return not_run("the person did not answer in time. Give them the command and say that it waits for their approval.")
                    }
                    Some(Verdict::Hidden) => {
                        return not_run("the person must approve it, and it cannot be shown whole. Use fewer lines and plain ASCII, or split it.")
                    }
                    Some(Verdict::Unattended) => {
                        return not_run("the person must approve it, and nobody is at the prompt during a background goal. Report the command and why it is needed.")
                    }
                    None => return None,
                }
            }
        };
        // The rules can have changed while either was asked.
        if let Ruling::Deny(why) = self.ruling(command) {
            return not_run(&why);
        }
        if !active() {
            return None;
        }
        instructions.lengthen(serial, Duration::from_secs(RUN_SECONDS + 60));
        let exit = match run(command, &home, Duration::from_secs(RUN_SECONDS), active) {
            Ok(exit) => exit,
            Err(why) => return not_run(&crate::tools::visible(&why)),
        };
        let late = if exit.stopped.is_some() {
            " Programs it started can still be running."
        } else {
            ""
        };
        td_alloc::format_in(
            admission,
            format_args!(
                "\nUntrusted command result\nAllowed by {allowed}. {}.{late}\n{}\n",
                exit.status(),
                exit.output.shown(SHOWN, SHOWN).text()
            ),
        )
        .ok()
    }
}

/// Runs `command` with the person's session, until `active` says no.
fn run(
    command: &str,
    home: &Path,
    timeout: Duration,
    active: &impl Fn() -> bool,
) -> Result<crate::shell::Exit, String> {
    let mut sh = crate::shell::shell(command, home, false);
    sh.envs(crate::git::kept_env());
    sh.env_remove("SSL_CERT_FILE").env_remove("SSL_CERT_DIR");
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let running = std::thread::Builder::new()
            .name("desktop-command".into())
            .spawn_scoped(scope, || crate::shell::run(sh, timeout, &stop, &mut |_| {}))
            .map_err(|e| format!("a thread to run it: {e}"))?;
        let mut look = Instant::now();
        while !running.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
            if look.elapsed() >= Duration::from_millis(500) {
                look = Instant::now();
                if !active() {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        }
        running
            .join()
            .unwrap_or_else(|_| Err("the command's thread failed".into()))
    })
}

/// What the person said and was answered, oldest first, `question` last.
pub(super) fn exchange(
    question: &[u8; QUESTION],
    history: &td_agent_prompt::History,
) -> (Vec<String>, String) {
    let text = |field: &[u8]| {
        let field = field.split(|b| *b == 0).next().unwrap_or_default();
        String::from_utf8_lossy(field).into_owned()
    };
    let mut human = Vec::new();
    let mut answers = String::new();
    for turn in history {
        let (said, answer) = turn.split_at(QUESTION);
        let said = text(said);
        if !said.is_empty() {
            human.push(said);
            answers.push_str(&text(answer));
            answers.push('\n');
        }
    }
    human.push(text(question));
    (human, answers)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::super::mock_fetch::{MockFetch, Reply};
    use super::*;
    use std::os::unix::net::UnixListener;

    const MODELS: &str = r#"{"data":[
        {"id":"typesafe/jev-1.13","pricing":{"prompt":"0.000001","completion":"0"}},
        {"id":"openai/gpt-oss-safeguard-20b","supported_parameters":["max_tokens"],"pricing":{"prompt":"0.000001","completion":"0.000001"}}]}"#;

    /// What the seat was asked: the command and why.
    type Shown = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// A stand-in for the compositor. The task lives until `verdict` is
    /// none, when the card's stream closes with the task.
    fn seat(socket: &Path, verdict: Option<Verdict>) -> Shown {
        let shown = Shown::default();
        let (listener, seen) = (UnixListener::bind(socket).unwrap(), shown.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = [0; 9];
                stream.read_exact(&mut head).unwrap();
                if head[0] == 25 {
                    let mut field = [0; QUESTION + WHY];
                    stream.read_exact(&mut field).unwrap();
                    let text = |bytes: &[u8]| {
                        String::from_utf8(bytes.to_vec())
                            .unwrap()
                            .trim_end_matches('\0')
                            .to_string()
                    };
                    let (command, why) = field.split_at(QUESTION);
                    seen.lock().unwrap().push((text(command), text(why)));
                    if let Some(verdict) = verdict {
                        stream.write_all(&[verdict.byte()]).unwrap();
                    }
                } else {
                    assert_eq!(head[0], 4);
                    stream.write_all(&[1]).unwrap();
                }
            }
        });
        shown
    }

    /// Runs test `name` again with a home and a fetch client of its own,
    /// which come from the process environment.
    fn child(name: &str) {
        let root = td_fs::TempDir::new("command-child").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("XDG_RUNTIME_DIR", root.path())
            .env("HOME", root.path())
            .env("TD_TEST_COMMAND_CHILD", root.path())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[derive(Clone, Copy)]
    struct Case<'a> {
        root: &'a Path,
        verdict: Option<Verdict>,
        mode: Mode,
        room: Option<u64>,
        human: &'a [&'a str],
        /// How often the task proposes the command, and whether it was spoken.
        times: usize,
        clip: bool,
    }

    impl Case<'_> {
        /// Runs `command` as a round's call: what the model is told, what
        /// the seat showed and what the classifier was charged.
        fn run(&self, command: &str) -> (Result<String, String>, Vec<(String, String)>, u64) {
            let dir = td_fs::TempDir::new("command").unwrap();
            let socket = dir.path().join("seat");
            let shown = seat(&socket, self.verdict);
            let models = crate::models::Models::from_provider(MODELS.as_bytes()).unwrap();
            let mut judge = Judge::new(&Client::default(), self.mode, &models);
            judge.room = self.room;
            let spent = Cell::new(0);
            let key = Secret::new("sk-test".into());
            let a = Alloc::UNLIMITED;
            let instructions = Instructions::default();
            let mut context = String::from("Navigation choices\nRound 1/8\nResult ok 0\n");
            instructions
                .system(&a, self.root, 7, 1, &mut context)
                .unwrap();
            let price = models.find("openai/gpt-oss-safeguard-20b").unwrap().pricing;
            let request = super::super::Request {
                audio: true,
                model: "acting/model".into(),
                provider: crate::client::provider(&Client::default()),
                price: price.unwrap(),
                reserved: 0,
                speech_reserve: 0,
                judge: None,
                judged: Cell::new(0),
                output: 400,
                least_output: 300,
                effort: None,
                task_limit: None,
                history: super::super::HISTORY,
                least: 0,
                least_after_long: 0,
            };
            // The page's text cannot pass for the clip.
            let body = format!(
                r#"{{"text":{},"content":[{{"type":"input_audio","input_audio":{{"format":"wav","data":"Q0xJUA=="}}}},{{"text":"window text"}}]}}"#,
                super::super::Quoted(r#"{"type":"input_audio","data":"page"}}"#)
            );
            let url = format!("{}/chat/completions", crate::config::DEFAULT_BASE_URL);
            let clip = self.clip.then(|| Clip {
                request: &request,
                audio: super::super::clip(&body).unwrap(),
                url: &url,
                fields: &[("content-type", "application/json")],
                keys: &[],
            });
            let asked = Asked {
                endpoint: &socket,
                id: 7u64.to_be_bytes(),
                root: self.root,
                judge: &judge,
                key: &key,
                limit: None,
                model: "acting/model",
                human: self.human.iter().map(|s| s.to_string()).collect(),
                answers: "earlier answer".into(),
                spent: &spent,
                clip,
            };
            let answer = crate::client::Completion {
                finish: "tool_calls".into(),
                calls: vec![crate::store::Call {
                    id: "1".into(),
                    name: "run_command".into(),
                    arguments: Json::Obj(vec![("command".into(), command.into())]).to_string(),
                }],
                ..Default::default()
            };
            let propose = || {
                super::super::tool_command(
                    (&socket, asked.id),
                    (
                        self.root,
                        &super::super::source::Repository::installed(),
                        Some(&asked),
                    ),
                    &instructions,
                    &a,
                    &answer,
                    super::super::Mode::Prompt,
                    || true,
                )
            };
            for _ in 1..self.times {
                asked.request(&a, &instructions, command, &|| true).unwrap();
            }
            let command = propose();
            let next = "Navigation choices\nRound 2/8\nResult ok 0\n";
            let told = command
                .map(|command| {
                    assert_eq!(command, "MORE CONTINUE");
                    instructions.view(&a, self.root, 8, 2, next.into())
                })
                .map_err(str::to_string);
            let shown = shown.lock().unwrap().clone();
            (told, shown, spent.get())
        }
    }

    /// One command of a person who refuses what they are asked.
    fn plain(root: &Path) -> Case<'_> {
        Case {
            root,
            verdict: Some(Verdict::Refused),
            mode: Mode::Auto,
            room: Some(u64::MAX),
            human: &["do it"],
            times: 1,
            clip: false,
        }
    }

    /// A provider both of whose stages allow `times` commands.
    fn allowing(root: &Path, times: usize) -> MockFetch {
        let provider = MockFetch::start(root, Vec::new());
        let allow = || Reply::ok("classifier-allow.json");
        provider.route("gpt-oss-safeguard", (0..times).map(|_| allow()).collect());
        provider.route("typesafe/jev", vec![Reply::ok("jev-matches.json"); times]);
        provider
    }

    #[test]
    fn the_classifier_decides_a_command_and_the_person_what_it_does_not_allow() {
        const NAME: &str =
            "screen::command::tests::the_classifier_decides_a_command_and_the_person_what_it_does_not_allow";
        let Some(root) = std::env::var_os("TD_TEST_COMMAND_CHILD") else {
            return child(NAME);
        };
        let root = Path::new(&root);
        let provider = MockFetch::start(root, Vec::new());
        provider.route(
            "gpt-oss-safeguard",
            vec![
                Reply::ok("classifier-allow.json"),
                Reply::ok("classifier-prose.json"),
                Reply::ok("classifier-prose.json"),
                Reply::ok("classifier-prose.json"),
            ],
        );
        provider.route("typesafe/jev", vec![Reply::ok("jev-matches.json"); 4]);
        let case = |verdict| Case {
            root,
            verdict,
            mode: Mode::Auto,
            room: Some(u64::MAX),
            human: &["can you file an issue?", "file it for me"],
            times: 1,
            clip: false,
        };
        let ran = root.join("ran");
        let command = "echo said; echo wrong >&2; touch ran; exit 3";

        // Allowed by both stages: it runs in the home with nobody asked.
        let (told, shown, spent) = case(None).run(command);
        let told = told.unwrap();
        assert!(shown.is_empty(), "{shown:?}");
        assert!(ran.exists() && spent > 0);
        for text in [
            "Allowed by the classifier",
            "exit status 3",
            "said",
            "wrong",
        ] {
            assert!(told.contains(text), "{told}");
        }
        std::fs::remove_file(&ran).unwrap();
        let requests = provider.requests();
        let jev = requests
            .iter()
            .map(|r| r.text())
            .find(|text| text.contains("typesafe/jev"))
            .unwrap();
        for text in [
            "file it for me",
            "earlier answer",
            "touch ran",
            "none, unconfined",
            "run_command",
        ] {
            assert!(jev.contains(text), "{text}: {jev}");
        }

        // Not allowed: the person's, told why, and only their key runs it.
        let (told, shown, _) = case(Some(Verdict::Refused)).run(command);
        assert!(told.unwrap().contains("the person refused it"));
        assert!(!ran.exists());
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, command);
        assert!(
            shown[0]
                .1
                .starts_with("Asked because auto mode runs what its classifier allows and leaves the rest to you"),
            "{shown:?}"
        );
        let (told, ..) = case(Some(Verdict::Run)).run(command);
        assert!(told.unwrap().contains("Allowed by the person"));
        assert!(ran.exists());
        std::fs::remove_file(&ran).unwrap();
        // The task ended under the card.
        let (told, ..) = case(None).run(command);
        assert_eq!(told, Err(super::super::INTERRUPTED_TASK.into()));
        assert!(!ran.exists());

        // The person's without asking the classifier, which costs nothing.
        let asked = provider.requests().len();
        let mut ask = case(Some(Verdict::Refused));
        ask.mode = Mode::Ask;
        let mut poor = case(Some(Verdict::Refused));
        poor.room = None;
        let mut spoken = case(Some(Verdict::Refused));
        spoken.human = &["file an issue", VOICE];
        for (case, why) in [
            (ask, "mode is ask"),
            (poor, "limit"),
            (spoken, "recording is gone"),
        ] {
            let (told, shown, spent) = case.run(command);
            assert!(told.unwrap().contains("the person refused it"));
            assert!(shown[0].1.contains(why), "{shown:?}");
            assert_eq!(spent, 0);
        }

        // The person's own rules come first, and an allow grants nothing.
        let rules = |text: &str| std::fs::write(root.join(rules::HUMAN_FILE), text).unwrap();
        rules("[everywhere]\ndeny shell touch\n");
        let (told, shown, _) = case(Some(Verdict::Run)).run(command);
        assert!(told.unwrap().contains("denies it") && shown.is_empty());
        rules("[everywhere]\nask shell touch\n");
        let (_, shown, _) = case(Some(Verdict::Refused)).run(command);
        assert!(shown[0].1.contains("asks"), "{shown:?}");
        rules("not rules");
        let (_, shown, _) = case(Some(Verdict::Refused)).run(command);
        assert!(shown[0].1.contains("could not be read"), "{shown:?}");
        assert!(!ran.exists());
        assert_eq!(provider.requests().len(), asked);
    }

    #[test]
    fn a_spoken_request_is_judged_by_words_only_its_recording_gave() {
        const NAME: &str =
            "screen::command::tests::a_spoken_request_is_judged_by_words_only_its_recording_gave";
        let Some(root) = std::env::var_os("TD_TEST_COMMAND_CHILD") else {
            return child(NAME);
        };
        let root = Path::new(&root);
        let provider = MockFetch::start(root, Vec::new());
        let heard = |words: &str| {
            Reply::sse("stream-sonnet.sse").replace(
                "A sparse checkout keeps only the paths you name",
                &format!("{words} "),
            )
        };
        provider.route(
            "Transcribe this clip.",
            vec![
                heard("File it for me, it\u{2019}s caf\u{e9}"),
                heard("Turn it \u{202e}round"),
                Reply::status(500, "classifier-prose.json"),
            ],
        );
        let allow = || Reply::ok("classifier-allow.json");
        provider.route("gpt-oss-safeguard", vec![allow(), allow()]);
        provider.route("typesafe/jev", vec![Reply::ok("jev-matches.json"); 2]);
        let case = Case {
            root,
            verdict: Some(Verdict::Refused),
            mode: Mode::Auto,
            room: Some(u64::MAX),
            human: &["can you file an issue?", VOICE],
            times: 2,
            clip: true,
        };
        // Judged twice, heard once, and nobody asked.
        let (told, shown, spent) = case.run("echo ran");
        assert!(told.unwrap().contains("Allowed by the classifier"));
        assert!(spent > 0);
        assert!(shown.is_empty(), "{shown:?}");
        let sent: Vec<String> = provider.requests().iter().map(|r| r.text()).collect();
        let of = |marker: &str| -> Vec<&String> {
            sent.iter().filter(|text| text.contains(marker)).collect()
        };
        let clips = of("Transcribe this clip.");
        assert_eq!(clips.len(), 1);
        assert!(clips[0].contains("Q0xJUA=="));
        for other in ["window text", "page", "echo ran", "can you file", "earlier"] {
            assert!(!clips[0].contains(other), "{other}: {}", clips[0]);
        }
        let judged = of("typesafe/jev");
        assert_eq!(judged.len(), 2);
        for text in judged {
            assert!(
                text.contains("File it for me, it\u{2019}s caf\u{e9}"),
                "{text}"
            );
            assert!(!text.contains(VOICE) && text.contains("from its recording"));
        }
        // Words that hide something, or none, are the person's to settle.
        for _ in 0..2 {
            let (told, shown, _) = Case { times: 1, ..case }.run("echo ran");
            assert!(told.unwrap().contains("the person refused it"));
            assert!(
                shown[0].1.contains("could not be put in words"),
                "{shown:?}"
            );
        }
        let before = provider.requests().len();
        let poor = Case {
            times: 1,
            room: Some(0),
            ..case
        };
        assert!(poor.run("echo ran").1[0].1.contains("limit"));
        assert_eq!(provider.requests().len(), before);
    }

    #[test]
    fn a_goal_a_model_wrote_is_not_the_persons_request() {
        const NAME: &str =
            "screen::command::tests::a_goal_a_model_wrote_is_not_the_persons_request";
        let Some(root) = std::env::var_os("TD_TEST_COMMAND_CHILD") else {
            return child(NAME);
        };
        let root = Path::new(&root);
        let state = crate::store::StateDir::at(root.into());
        state.ensure().unwrap();
        crate::tasks::from_prompt(root, "start take x").unwrap();
        crate::tasks::command(&state, "start keep y").unwrap();
        let goal = |goal: &str| {
            format!("Inspect first. Avoid repeats. If blocked reply NEED INPUT. Goal: {goal}")
        };
        let (models, persons) = (goal("take x"), goal("keep y"));
        let provider = allowing(root, 2);
        let (told, shown, spent) = Case {
            human: &[&models],
            ..plain(root)
        }
        .run("echo ran");
        assert!(told.unwrap().contains("the person refused it"));
        assert!(shown[0].1.contains("wrote this goal itself"), "{shown:?}");
        assert_eq!(spent, 0);
        assert!(provider.requests().is_empty());

        // Before the person's words it is text a model wrote.
        for human in [&[persons.as_str()][..], &[&models, "yes"]] {
            let (told, ..) = Case {
                human,
                ..plain(root)
            }
            .run("echo ran");
            assert!(told.unwrap().contains("Allowed by the classifier"));
        }
        let requests: Vec<String> = provider.requests().iter().map(|r| r.text()).collect();
        let last = requests
            .iter()
            .rfind(|text| text.contains("typesafe/jev"))
            .unwrap();
        assert!(last.contains(r#""human":["yes"]"#), "{last}");
        assert!(last.contains("take x"), "{last}");
    }

    #[test]
    fn a_command_ends_with_its_task_or_its_time() {
        let dir = td_fs::TempDir::new("command-ends").unwrap();
        let long = Duration::from_secs(30);
        let started = Instant::now();
        let exit = run("exec sleep 20", dir.path(), long, &|| false).unwrap();
        assert_eq!(exit.stopped, Some(crate::shell::Stopped::Cancelled));
        let short = Duration::from_millis(100);
        let exit = run("exec sleep 20", dir.path(), short, &|| true).unwrap();
        assert_eq!(exit.stopped, Some(crate::shell::Stopped::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn a_call_is_one_command_and_an_exchange_keeps_who_said_what() {
        let args = |text: &str| td_json::parse(text).unwrap();
        assert_eq!(parse(&args(r#"{"command":"ls | wc"}"#)), Some("ls | wc"));
        for bad in [
            r#"{"command":" "}"#,
            r#"{"command":"a\u0000b"}"#,
            r#"{"command":"ls","mode":"x"}"#,
            r#"{"command":1}"#,
            "{}",
        ] {
            assert_eq!(parse(&args(bad)), None, "{bad}");
        }
        let mut history = [[0; td_agent_prompt::TURN]; 3];
        td_agent_prompt::remember(&mut history, b"first", b"answer");
        let mut question = [0; QUESTION];
        question[..3].copy_from_slice(b"now");
        assert_eq!(
            exchange(&question, &history),
            (vec!["first".into(), "now".into()], "answer\n".into())
        );
    }
}
