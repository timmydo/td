//! Requests to Azure through td-net, and what a resource's own reading
//! says of it. A write is believed only once the resource reads back.
use super::resource::{self, Step, Storage};
use super::{Profile, Result};
use crate::parse;
use crate::signin;
use std::time::{Duration, Instant};
use td_alloc::format_into;
use td_json::arena::{Token, Value};

const BAD: &str = "unexpected Azure response";
const DIFFERS: &str = "an existing resource differs from the profile, nothing was changed";
const FAILED: &str = "Azure reports a failed resource, see the group's activity log";
const SLOW: &str = "Azure has not finished in time, check status and repeat the command";
/// The longest wait for one resource.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

/// Whose token signs, and where td-net finds it.
pub(super) enum Bearer<'a> {
    /// The daily account's file, which only td-net opens.
    File(&'a str),
    /// A token in this process's memory, sent over a private pipe.
    Held(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum State {
    Absent,
    Pending,
    Ready,
    Failed,
    Different,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Different => "different",
        }
    }
}

pub(super) struct Api<'a> {
    helper: &'a str,
    bearer: Bearer<'a>,
    bytes: [u8; 65537],
    tokens: [Token; 4096],
}

/// Compares configured fields only: Azure adds many of its own. It returns
/// identifiers in a letter case of its choice, may order lists differently,
/// and need not repeat a Standard security type.
pub(super) fn matches(expected: Value<'_>, actual: Value<'_>) -> bool {
    if let Some(mut fields) = expected.as_object() {
        return actual.as_object().is_some()
            && fields.all(|(key, v)| match actual.get(key) {
                None => key == "securityProfile",
                Some(a) => matches(v, a),
            });
    }
    if let (Some(mut wanted), Some(found)) = (expected.as_array(), actual.as_array()) {
        return wanted.len() == found.len()
            && wanted.all(|v| {
                actual
                    .as_array()
                    .is_some_and(|mut found| found.any(|a| matches(v, a)))
            });
    }
    if let (Some(a), Some(b)) = (expected.as_str(), actual.as_str()) {
        return a == b || (a.starts_with("/subscriptions/") && a.eq_ignore_ascii_case(b));
    }
    if let Some(n) = expected.as_number() {
        return Some(n) == actual.as_number();
    }
    expected.as_bool().is_some() && expected.as_bool() == actual.as_bool()
}

fn state(expected: &str, actual: Value<'_>) -> Result<State> {
    match actual
        .get("properties")
        .and_then(|p| p.get("provisioningState"))
        .map(|s| s.as_str())
    {
        // Locks and role assignments have no such state.
        None | Some(Some("Succeeded")) => (),
        Some(Some("Failed" | "Canceled")) => return Ok(State::Failed),
        Some(_) => return Ok(State::Pending),
    }
    let mut copy = [0; 4096];
    let copy = copy.get_mut(..expected.len()).ok_or(BAD)?;
    copy.copy_from_slice(expected.as_bytes());
    let mut tokens = [Token::EMPTY; 256];
    Ok(if matches(parse(copy, &mut tokens)?, actual) {
        State::Ready
    } else {
        State::Different
    })
}

impl<'a> Api<'a> {
    pub fn new(helper: &'a str, bearer: Bearer<'a>) -> Self {
        Self {
            helper,
            bearer,
            bytes: [0; 65537],
            tokens: [Token::EMPTY; 4096],
        }
    }

    /// One request. None is a confirmed absence.
    fn send(&mut self, method: &str, url: &str, body: &str) -> Result<Option<Value<'_>>> {
        const LIMIT: Duration = Duration::from_secs(100);
        let used = match self.bearer {
            Bearer::File(path) => signin::call(
                self.helper,
                &["azure", path, method, url],
                &[body.as_bytes()],
                LIMIT,
                &mut self.bytes,
            ),
            Bearer::Held(token) => signin::call(
                self.helper,
                &["azure", "operator", method, url],
                &[token.as_bytes(), b"\n", body.as_bytes()],
                LIMIT,
                &mut self.bytes,
            ),
        }?;
        let reply = parse(self.bytes.get_mut(..used).ok_or(BAD)?, &mut self.tokens)?;
        let status = reply.get("status").and_then(|v| v.as_number());
        let body = reply.get("body").ok_or(BAD)?;
        match (method, status) {
            ("GET", Some("404")) => Ok(None),
            ("GET", Some("200")) => Ok(Some(body)),
            ("GET", _) => Err(BAD),
            (_, Some("200" | "201" | "202" | "204")) => Ok(Some(body)),
            _ => Err(BAD),
        }
    }

    /// Reads `url` and hands the reply to `f`.
    pub fn read<T>(
        &mut self,
        url: &str,
        f: impl FnOnce(Value<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.send("GET", url, "")?.map(f).transpose()
    }

    /// Reads one planned resource and hands it to `f`.
    pub fn look<T>(
        &mut self,
        p: &Profile<'_>,
        step: Step<'_>,
        f: impl FnOnce(Value<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut url = [0; 1024];
        let url = step.url(p, &mut url)?;
        self.read(url, f)
    }

    pub fn state(&mut self, p: &Profile<'_>, step: Step<'_>) -> Result<State> {
        let mut buf = Storage::EMPTY;
        let r = step.resource(p, &mut buf)?;
        let found = self.read(r.read, |actual| state(r.body, actual));
        Ok(found
            .inspect_err(|_| eprintln!("td-infra: reading {} failed", r.kind))?
            .unwrap_or(State::Absent))
    }

    /// The resource as planned: found so, or created and read back.
    pub fn ensure(&mut self, p: &Profile<'_>, step: Step<'_>) -> Result<()> {
        match self.state(p, step)? {
            State::Ready => return Ok(()),
            State::Pending => (),
            State::Absent => self.create(p, step)?,
            found => return refuse(step, found),
        }
        self.until(
            || eprintln!("td-infra: waiting for {}", step.kind()),
            |api| match api.state(p, step)? {
                State::Ready => Ok(true),
                State::Absent | State::Pending => Ok(false),
                found => refuse(step, found).map(|()| false),
            },
        )
    }

    /// Writes a resource that was just read as absent.
    pub fn create(&mut self, p: &Profile<'_>, step: Step<'_>) -> Result<()> {
        let mut buf = Storage::EMPTY;
        let r = step.resource(p, &mut buf)?;
        eprintln!("td-infra: creating {}", r.kind);
        self.send("PUT", r.create, r.body).map(|_| ())
    }

    /// Refuses unless the resource is there as planned.
    pub fn require(
        &mut self,
        p: &Profile<'_>,
        step: Step<'_>,
        missing: &'static str,
    ) -> Result<()> {
        match self.state(p, step)? {
            State::Ready => Ok(()),
            State::Absent => Err(missing),
            found => refuse(step, found),
        }
    }

    /// Deletes a resource and waits until it reads as absent.
    pub fn delete(&mut self, p: &Profile<'_>, step: Step<'_>) -> Result<()> {
        let mut url = [0; 1024];
        let url = step.url(p, &mut url)?;
        eprintln!("td-infra: deleting {}", step.kind());
        self.send("DELETE", url, "")?;
        self.gone(p, step)
    }

    /// Waits until a resource that is being deleted reads as absent.
    pub fn gone(&mut self, p: &Profile<'_>, step: Step<'_>) -> Result<()> {
        self.until(
            || eprintln!("td-infra: waiting until {} is gone", step.kind()),
            |api| Ok(api.look(p, step, |_| Ok(()))?.is_none()),
        )
    }

    fn disk_is(&mut self, p: &Profile<'_>, disk: Step<'_>, states: &[&str]) -> Result<bool> {
        let found = self.look(p, disk, |v| {
            let state = v
                .get("properties")
                .and_then(|p| p.get("diskState"))
                .and_then(|s| s.as_str())
                .ok_or(BAD)?;
            Ok(states.contains(&state))
        })?;
        Ok(found == Some(true))
    }

    /// Waits until a disk is in `state`, one of Azure's own words.
    pub fn await_disk(&mut self, p: &Profile<'_>, disk: Step<'_>, state: &str) -> Result<()> {
        self.until(
            || eprintln!("td-infra: waiting for {} to be {state}", disk.kind()),
            |api| api.disk_is(p, disk, &[state]),
        )
    }

    /// Ends any write grant on a temporary disk and deletes it.
    pub fn discard(&mut self, p: &Profile<'_>, disk: Step<'_>) -> Result<()> {
        if self.look(p, disk, |_| Ok(()))?.is_none() {
            return Ok(());
        }
        if self.disk_is(p, disk, &["ActiveUpload", "ActiveSAS"])? {
            let mut url = [0; 1024];
            let url = resource::revoke_url(p, disk, &mut url)?;
            self.send("POST", url, "")?;
            self.until(
                || eprintln!("td-infra: ending the last transfer"),
                |api| Ok(!api.disk_is(p, disk, &["ActiveUpload", "ActiveSAS"])?),
            )?;
        }
        self.delete(p, disk)
    }

    /// Has td-net fill a temporary disk. It alone sees where to.
    pub fn fill(&mut self, p: &Profile<'_>, disk: Step<'_>, file: &str, size: u64) -> Result<()> {
        let Bearer::File(token) = self.bearer else {
            return Err(BAD);
        };
        let mut url = [0; 1024];
        let url = disk.url(p, &mut url)?;
        eprintln!("td-infra: uploading {size} bytes");
        let used = signin::call(
            self.helper,
            &["azure", token, "UPLOAD", url, p.location, file],
            &[],
            // td-net bounds the transfer itself at 40 minutes.
            Duration::from_secs(45 * 60),
            &mut self.bytes,
        )
        .map_err(|_| "upload failed, repeat the command to start over")?;
        let reply = parse(self.bytes.get_mut(..used).ok_or(BAD)?, &mut self.tokens)?;
        let mut digits = [0; 20];
        let digits = format_into(&mut digits, format_args!("{size}")).map_err(|_| BAD)?;
        let sent = reply.get("body").and_then(|b| b.get("bytes"));
        if sent.and_then(|n| n.as_number()) != Some(digits) {
            return Err(BAD);
        }
        Ok(())
    }

    fn until(
        &mut self,
        say: impl FnOnce(),
        mut done: impl FnMut(&mut Self) -> Result<bool>,
    ) -> Result<()> {
        let end = Instant::now().checked_add(PATIENCE).ok_or(SLOW)?;
        let mut pause = Duration::from_millis(100);
        let mut say = Some(say);
        while !done(self)? {
            if Instant::now() >= end {
                return Err(SLOW);
            }
            if pause >= Duration::from_secs(1) {
                if let Some(say) = say.take() {
                    say();
                }
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(5));
        }
        Ok(())
    }
}

fn refuse(step: Step<'_>, found: State) -> Result<()> {
    eprintln!("td-infra: {} is {}", step.kind(), found.word());
    Err(match found {
        State::Failed => FAILED,
        State::Pending => SLOW,
        _ => DIFFERS,
    })
}
