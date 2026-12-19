//! One synthetic OpenRouter session. No broker, desktop or audio devices.
use crate::{config, cost, key};
use std::io::{self, Write};
use std::time::{Duration, Instant};
use td_alloc::Alloc;
use td_fetch_client::{SocketMessage, WebSocket};
use td_json::arena::{parse, ParseLimits, Token};

const HELP: &str = "usage: td-agent live-check
Run one billable GPT-Live 1.2 check on OpenRouter with the configured key.
Sends a fixed td-web question and silence. No microphone or desktop access.
Allows 0.025 credits against max_cost_per_turn at the alpha rate of 0.05/min.
Runs separately from conversation and day accounting. No automatic retries.";
// GPT-Live defaults to client delegation. OpenRouter rejects an explicit
// session.delegation, even when it names that default.
const START: &str = r#"{
    "type":"session.start",
    "session":{
        "model":"gpt-live-1.2",
        "instructions":"This is a connectivity test. Delegate all requests for desktop information immediately to the client. Never invent a result. Say only the returned title.",
        "audio":{"format":{"type":"audio/pcm","rate":24000},"output":{"voice":"marin"}},
        "input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"Begin immediately by delegating the user's lookup to the client, then speak the result."}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"What is the title of the active td-web tab?"}]}
        ]
    }
}"#;
const CLOSE: &str = r#"{"type":"session.close"}"#;
const CHUNK: Duration = Duration::from_millis(100);
const BAD: &str = "unexpected GPT-Live event";
const WRITE: &str = "could not send GPT-Live event";
const OUTPUT: &str = "could not write live-check output";
const MAX: usize = 128 * 1024;
type Check<T = ()> = Result<T, &'static str>;

pub fn run(a: &Alloc, args: &[String]) -> Result<(), String> {
    let result = match args {
        [help] if help == "--help" || help == "-h" => {
            let mut out = io::stdout().lock();
            writeln!(out, "{HELP}")
                .and_then(|()| out.flush())
                .map_err(|_| OUTPUT)
        }
        [] => check(a),
        _ => Err(HELP),
    };
    result.map_err(|s| td_alloc::string_in(a, s).unwrap_or_default())
}

fn check(a: &Alloc) -> Check {
    let path = config::path(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
    .ok_or("no td-agent configuration path")?;
    let cfg = config::load(Some(&path)).map_err(|_| "could not read td-agent configuration")?;
    if cfg.client.base_url != config::DEFAULT_BASE_URL {
        return Err("live-check requires the default OpenRouter base_url");
    }
    if cfg
        .client
        .limits
        .turn
        .is_some_and(|limit| limit < cost::ONE / 40)
    {
        return Err("live-check needs 0.025 credits within max_cost_per_turn");
    }
    let path = key::path(&path).ok_or("no td-agent key path")?;
    let secret = key::read(&path).map_err(|_| "could not read td-agent's OpenRouter key")?;
    let mut frame = td_alloc::filled_vec(a, MAX, 0u8).map_err(|_| "no room for Live events")?;
    let mut pcm = td_alloc::filled_vec(a, MAX, 0u8).map_err(|_| "no room for Live audio")?;
    let mut socket = WebSocket::openrouter_live(secret.expose(), Duration::from_secs(16))
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidInput => "expected an OpenRouter key",
            std::io::ErrorKind::PermissionDenied => {
                "Live access refused. Check network policy, key, credits and workspace Realtime access"
            }
            _ => "Live connection failed. Check td-fetchd --openrouter-live and OpenRouter availability",
        })?;
    drop(secret);
    let mut report = Report::default();
    let result = session(&mut socket, &mut report, &mut frame, &mut pcm);
    drop(socket);
    write_report(&report, io::stdout().lock()).map_err(|_| OUTPUT)?;
    result
}

fn write_report(report: &Report, mut out: impl Write) -> io::Result<()> {
    writeln!(
        out,
        "Connected. Started {}. Client delegation answered {}.",
        report.started, report.answered
    )?;
    writeln!(
        out,
        "Non-silent audio received {}. Non-silent audio after reply {}. Title in transcript {}. Closed {}.",
        report.received_audio,
        report.audio,
        report.title(),
        report.closed
    )?;
    if let Some(failure) = &report.failure {
        failure.write(&mut out, report.started)?;
    }
    if let Some(seconds) = report.seconds {
        writeln!(out, "Reported duration {seconds} seconds.")?;
    }
    match report.cost {
        Some(n) => writeln!(out, "Provider usage.cost {}", cost::display(n)),
        None => writeln!(
            out,
            "No numeric usage.cost reported. Check OpenRouter activity for charges."
        ),
    }?;
    out.flush()
}

fn session(socket: &mut WebSocket, report: &mut Report, frame: &mut [u8], pcm: &mut [u8]) -> Check {
    // 100 ms of 24 kHz mono PCM16 silence encodes to 6400 A's.
    let mut storage = [0; 6500];
    let silence = td_alloc::format_into(
        &mut storage,
        format_args!(
            r#"{{"type":"session.input_audio.append","audio":"{:A<6400}"}}"#,
            ""
        ),
    )
    .map_err(|_| WRITE)?;
    let mut next = Instant::now();
    let stop = next + Duration::from_secs(9);
    let finalize = Duration::from_secs(5);
    let mut end = stop + finalize;
    socket.send(SocketMessage::Text(START)).map_err(|_| WRITE)?;
    while Instant::now() < end {
        let now = Instant::now();
        if !report.closing && (now >= stop || report.complete()) {
            socket.send(SocketMessage::Text(CLOSE)).map_err(|_| WRITE)?;
            report.closing = true;
            end = end.min(now + finalize);
        }
        if report.started && !report.closing && now >= next {
            socket
                .send(SocketMessage::Text(silence))
                .map_err(|_| WRITE)?;
            next = now + CHUNK;
        }
        let wait = if report.started && !report.closing {
            next.min(stop)
        } else if report.closing {
            end
        } else {
            stop
        };
        let Some(wait) = wait
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            continue;
        };
        let n = match socket
            .receive(frame, wait)
            .map_err(|_| "Live connection ended before session.closed")?
        {
            None => continue,
            Some(SocketMessage::Text(text)) => text.len(),
            _ => return Err(BAD),
        };
        report.observe(frame.get_mut(..n).ok_or(BAD)?, pcm, |text| {
            socket.send(SocketMessage::Text(text)).map_err(|_| WRITE)
        })?;
        if report.closed {
            return if report.complete() {
                Ok(())
            } else {
                Err("Live round trip incomplete. Client delegation and spoken output remain unverified")
            };
        }
    }
    Err("timed out waiting for session.closed")
}

// Only fixed labels leave the event buffer. Even error.param can echo input.
struct Failure {
    kind: Option<&'static str>,
    code: Option<&'static str>,
    param: Option<&'static str>,
    retryable: Option<bool>,
    mentions_credits: bool,
}

impl Failure {
    fn read(event: td_json::arena::Value<'_>) -> Self {
        let error = event.get("error").unwrap_or(event);
        let field = |name| error.get(name).and_then(|v| v.as_str());
        let known = |name, choices: &'static [&'static str]| {
            let value = field(name)?;
            choices.iter().copied().find(|word| *word == value)
        };
        Self {
            kind: known(
                "type",
                &[
                    "invalid_request_error",
                    "server_error",
                    "authentication_error",
                    "permission_error",
                    "rate_limit_error",
                    "api_error",
                ],
            ),
            code: known(
                "code",
                &[
                    "session_option_ignored",
                    "unsupported_option",
                    "unpriced_option",
                    "client_frame_rejected",
                    "provider_unavailable",
                    "relay_error",
                    "authorization_unavailable",
                    "server_restart",
                    "idle_timeout",
                    "max_session_duration",
                    "reservation_expired",
                    "session_limit_reached",
                    "rate_limited",
                    "access_revoked",
                    "budget_exhausted",
                    "insufficient_credits",
                    "insufficient_quota",
                    "model_not_found",
                    "invalid_model",
                    "unknown_parameter",
                    "missing_required_parameter",
                    "invalid_type",
                    "invalid_value",
                    "unsupported_value",
                    "invalid_request_error",
                    "server_error",
                ],
            ),
            param: known(
                "param",
                &[
                    "session",
                    "model",
                    "session.model",
                    "session.instructions",
                    "session.input",
                    "session.audio",
                    "session.audio.format",
                    "session.audio.format.rate",
                    "session.audio.format.type",
                    "session.audio.output",
                    "session.audio.output.voice",
                    "session.delegation",
                    "session.delegation.type",
                    "audio",
                    "delegation_id",
                    "content",
                ],
            ),
            retryable: error
                .get("retryable")
                .and_then(|v| v.as_bool())
                .or_else(|| event.get("retryable").and_then(|v| v.as_bool())),
            // A credit error can arrive without a recognized code or param.
            mentions_credits: field("message").is_some_and(|text| {
                text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| word.eq_ignore_ascii_case("credits"))
            }),
        }
    }

    fn write(&self, mut out: impl Write, started: bool) -> io::Result<()> {
        let when = if started { "after" } else { "before" };
        write!(out, "Provider error {when} session.started.")?;
        for (label, value) in [
            ("Type", self.kind),
            ("Code", self.code),
            ("Field", self.param),
        ] {
            if let Some(v) = value {
                write!(out, " {label} {v}.")?;
            }
        }
        if let Some(yes) = self.retryable {
            write!(out, " Provider marked retryable {yes}.")?;
        }
        writeln!(out)?;
        if self.mentions_credits {
            writeln!(
                out,
                "Provider message mentions credits. Check OpenRouter balance, spend holds and key limits."
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Report {
    failure: Option<Failure>,
    started: bool,
    answered: bool,
    received_audio: bool,
    audio: bool,
    matched: usize,
    closing: bool,
    closed: bool,
    seconds: Option<f64>,
    cost: Option<u64>,
}

const TITLE: &[u8] = b"cedar garden";
impl Report {
    fn title(&self) -> bool {
        self.matched == TITLE.len()
    }
    fn complete(&self) -> bool {
        self.answered && self.audio && self.title()
    }

    fn observe(
        &mut self,
        frame: &mut [u8],
        pcm: &mut [u8],
        send: impl FnOnce(&str) -> Check,
    ) -> Check {
        let mut tokens = [Token::EMPTY; 512];
        let limits = ParseLimits {
            max_depth: 12,
            max_tokens: tokens.len(),
            max_bytes: MAX,
        };
        let doc = parse(frame, &mut tokens, limits).map_err(|_| BAD)?;
        let event = doc.root();
        let kind = event.get("type").and_then(|v| v.as_str()).ok_or(BAD)?;
        match kind {
            "error" | "session.error" => {
                self.failure = Some(Failure::read(event));
                return Err("Live check stopped after provider error");
            }
            "session.started" if !self.started && !self.closing => self.started = true,
            "session.started" => return Err(BAD),
            "session.delegation.created" if !self.closing && !self.answered => {
                let delegation = event.get("delegation").ok_or(BAD)?;
                if !self.started
                    || delegation.get("target").and_then(|v| v.as_str()) != Some("client")
                {
                    return Err("expected a client delegation");
                }
                let id = delegation
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 128
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
                    .ok_or(BAD)?;
                let mut storage = [0; 320];
                let reply = td_alloc::format_into(
                    &mut storage,
                    format_args!(r#"{{"type":"session.commentary.append","delegation_id":"{id}","content":"The fixture title is Cedar Garden."}}"#),
                ).map_err(|_|BAD)?;
                send(reply)?;
                self.answered = true;
            }
            "session.output_audio.delta" if self.started && !self.audio => {
                let delta = event.get("delta").and_then(|v| v.as_str()).ok_or(BAD)?;
                let n = td_encoding::from_base64_into(delta.as_bytes(), pcm).ok_or(BAD)?;
                if n % 2 != 0 {
                    return Err(BAD);
                }
                if pcm.get(..n).ok_or(BAD)?.iter().any(|&b| b != 0) {
                    self.received_audio = true;
                    self.audio = self.answered;
                }
            }
            "session.output_transcript.delta" if self.answered => {
                let delta = event.get("delta").and_then(|v| v.as_str()).ok_or(BAD)?;
                for byte in delta.bytes() {
                    if self.title() {
                        break;
                    }
                    let byte = byte.to_ascii_lowercase();
                    if TITLE.get(self.matched) == Some(&byte) {
                        self.matched += 1
                    } else {
                        self.matched = usize::from(byte == b'c')
                    }
                }
            }
            "session.closed" => {
                self.closed = true;
                if let Some(usage) = event.get("usage").filter(|v| v.as_object().is_some()) {
                    self.seconds = usage
                        .get("seconds")
                        .and_then(|v| v.as_number())
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|s| s.is_finite() && *s >= 0.0);
                    self.cost = usage
                        .get("cost")
                        .and_then(|v| v.as_number())
                        .and_then(|s| cost::parse(s, true));
                }
                if !self.closing {
                    return Err("Live session closed early");
                }
                if event.get("reason").and_then(|v| v.as_str()) != Some("close_requested") {
                    return Err("provider did not confirm a normal Live close");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    const STARTED: &str =
        r#"{"type":"session.started","session":{"delegation":{"type":"client"}}}"#;
    const ASK: &str =
        r#"{"type":"session.delegation.created","delegation":{"id":"item_1","target":"client"}}"#;
    const AUDIO: &str = r#"{"type":"session.output_audio.delta","delta":"AQA="}"#;
    const CLOSED: &str = r#"{"type":"session.closed","reason":"close_requested","usage":{"seconds":3.5,"cost":0.003}}"#;

    fn event(r: &mut Report, s: &str) -> Check {
        r.observe(&mut s.as_bytes().to_vec(), &mut [0; 32], |_| {
            panic!("unexpected reply")
        })
    }

    #[test]
    fn only_a_correlated_reply_followed_by_audio_and_the_fixture_title_passes() {
        let start = td_json::parse(START).unwrap();
        assert!(start.get("session").unwrap().get("delegation").is_none());
        assert!(!START.contains("Cedar"));
        let mut r = Report::default();
        event(&mut r, STARTED).unwrap();
        event(&mut r, AUDIO).unwrap();
        event(
            &mut r,
            r#"{"type":"session.output_transcript.delta","delta":"Cedar Garden"}"#,
        )
        .unwrap();
        assert!(r.received_audio && !r.answered && !r.title() && !r.audio);
        r.observe(&mut ASK.as_bytes().to_vec(), &mut [], |reply| {
            let obj = td_json::parse(reply).unwrap();
            assert_eq!(obj.get("delegation_id").unwrap().as_str(), Some("item_1"));
            assert_eq!(
                obj.get("type").unwrap().as_str(),
                Some("session.commentary.append")
            );
            assert!(obj
                .get("content")
                .unwrap()
                .as_str()
                .unwrap()
                .contains("Cedar Garden"));
            Ok(())
        })
        .unwrap();
        event(&mut r, ASK).unwrap();
        event(
            &mut r,
            r#"{"type":"session.output_transcript.delta","delta":"Ce"}"#,
        )
        .unwrap();
        event(
            &mut r,
            r#"{"type":"session.output_transcript.delta","delta":"dar Garden."}"#,
        )
        .unwrap();
        event(
            &mut r,
            r#"{"type":"session.output_audio.delta","delta":"AAA="}"#,
        )
        .unwrap();
        assert!(r.title() && !r.complete());
        event(&mut r, AUDIO).unwrap();
        assert!(r.complete() && !r.closed);
        r.closing = true;
        event(&mut r, CLOSED).unwrap();
        assert!(r.closed);
        assert_eq!(r.seconds, Some(3.5));
        assert_eq!(r.cost, Some(3 * cost::ONE / 1000));
    }

    #[test]
    fn never_echo_bad_ids_or_treat_a_start_or_provider_error_as_success() {
        let mut r = Report::default();
        assert!(event(&mut r, ASK).is_err());
        event(&mut r, STARTED).unwrap();
        for invalid in [
            STARTED,
            r#"{"type":"error","message":"secret"}"#,
            &ASK.replace("client", "responses"),
            &ASK.replace("item_1", r#"id\"inject"#),
            &ASK.replace("item_1", &"z".repeat(129)),
            CLOSED,
        ] {
            assert!(!event(&mut r, invalid).unwrap_err().contains("secret"));
            assert!(!r.answered && !r.complete());
        }
    }
    #[test]
    fn startup_errors_identify_the_refused_field_without_printing_provider_text() {
        let mut r = Report::default();
        let err = event(
            &mut r,
            r#"{
            "type":"error",
            "error":{"type":"invalid_request_error","code":"client_frame_rejected",
                "param":"session.delegation","message":"sk-or-private\n\u001b[2J",
                "event_id":"private","retryable":false}
        }"#,
        )
        .unwrap_err();
        let mut output = Vec::new();
        write_report(&r, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("before session.started"), "{text}");
        assert!(
            text.contains("client_frame_rejected")
                && text.contains("session.delegation")
                && text.contains("retryable false"),
            "{text}"
        );
        assert!(!text.contains("private") && !text.contains('\x1b') && !err.contains("private"));
    }

    #[test]
    fn invalid_model_is_reported_without_the_model_value() {
        let mut r = Report::default();
        let body = r#"{"type":"error","error":{"code":"invalid_model","param":"session.model","message":"private"}}"#;
        assert!(event(&mut r, body).is_err());
        let mut output = Vec::new();
        write_report(&r, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("invalid_model") && !text.contains("private"),
            "{text}"
        );
    }

    #[test]
    fn unrecognized_error_fields_and_opaque_messages_are_never_echoed() {
        let mut r = Report::default();
        event(&mut r, STARTED).unwrap();
        for body in [
            r#"{"type":"session.error","error":{"type":"sk-or-private","code":"private_token","param":"session.input.private","message":"private","retryable":"private"}}"#,
            r#"{"type":"error","message":"private"}"#,
        ] {
            assert!(event(&mut r, body).is_err());
            let mut output = Vec::new();
            write_report(&r, &mut output).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains("after session.started"), "{text}");
            assert!(!text.contains("private") && !text.contains("retryable"));
        }
    }

    #[test]
    fn failed_close_preserves_final_usage() {
        let mut r = Report {
            closing: true,
            answered: true,
            matched: TITLE.len(),
            audio: true,
            ..Report::default()
        };
        assert!(r.complete());
        assert!(event(
            &mut r,
            &CLOSED.replace("close_requested", "connection_lost")
        )
        .is_err());
        assert_eq!(r.seconds, Some(3.5));
        assert_eq!(r.cost, Some(3 * cost::ONE / 1000));
    }

    #[test]
    fn missing_cost_is_not_a_zero_charge() {
        let mut r = Report {
            closing: true,
            ..Report::default()
        };
        event(
            &mut r,
            r#"{"type":"session.closed","reason":"close_requested","usage":{"seconds":1}}"#,
        )
        .unwrap();
        assert!(r.closed && r.cost.is_none() && !r.complete());
    }
}
