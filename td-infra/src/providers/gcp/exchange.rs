//! One state machine for td-net and the local agent protocol. Never
//! follow provider links or replay writes on an uncertain response.
pub(super) mod preflight;
mod schedule;
use super::resource::{self, Step, PROVISION, PUBLISH};
use crate::parse;
use crate::profile::{Profile, Result};
use crate::providers::{cloudflare, Resource, Storage};
use std::io::{BufRead, Write};
use std::net::Ipv4Addr;
use td_json::arena::{Token, Value};

const IO: &str = "transport failed, inspect state before retry";
const CONFLICT: &str = "resource mismatch, refusing to modify";
const WAIT: &str = "operation pending, inspect state before retry";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Read,
    Reconcile,
    CreateOnly,
}

struct Session<'a, R, W> {
    profile: &'a Profile<'a>,
    driver: Option<&'a super::cloud::Driver<'a>>,
    in_use: bool,
    input: R,
    output: W,
    address: Option<Ipv4Addr>,
    disk: Option<u64>,
    used_disk: bool,
    snapshot: Option<u64>,
    policy: Option<u64>,
    image: Option<u64>,
}

pub(super) struct Reply {
    pub(super) bytes: [u8; 65537],
    pub(super) tokens: [Token; 4096],
}

impl Reply {
    pub(super) fn read(&mut self, input: &mut impl BufRead) -> Result<Value<'_>> {
        let mut len = 0;
        loop {
            let mut byte = [0];
            input.read_exact(&mut byte).map_err(|_| IO)?;
            let [b] = byte;
            if b == b'\n' {
                break;
            }
            *self
                .bytes
                .get_mut(..65536)
                .and_then(|b| b.get_mut(len))
                .ok_or("reply too large")? = b;
            len += 1;
        }
        parse(self.bytes.get_mut(..len).ok_or(IO)?, &mut self.tokens)
    }
}

fn field<'a>(v: Value<'a>, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(|v| v.as_str())
        .ok_or("missing reply field")
}

pub(super) fn operation_url<'a>(scope: &str, name: &str, path: &'a mut [u8]) -> Result<&'a str> {
    if !(2..=128).contains(&name.len())
        || !name.starts_with(|c: char| c.is_ascii_lowercase())
        || name.ends_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("invalid operation name");
    }
    td_alloc::format_into(path, format_args!("{scope}/operations/{name}")).map_err(|_| IO)
}

pub(super) fn completed(body: Value<'_>) -> Result<bool> {
    if ["error", "httpErrorStatusCode", "httpErrorMessage"]
        .iter()
        .any(|k| body.get(k).is_some())
    {
        return Err("cloud operation failed");
    }
    match field(body, "status")? {
        "DONE" => Ok(true),
        "PENDING" | "RUNNING" => Ok(false),
        _ => Err("unknown cloud operation status"),
    }
}

fn id(v: Value<'_>, key: &str) -> Result<u64> {
    field(v, key)?
        .parse::<u64>()
        .ok()
        .filter(|n| *n != 0)
        .ok_or("invalid resource ID")
}

fn used_disk(v: Value<'_>) -> bool {
    v.get("lastAttachTimestamp").is_some()
        || v.get("lastDetachTimestamp").is_some()
        || v.get("users")
            .is_some_and(|a| a.as_array().map(|a| a.len()) != Some(0))
}

fn observed<'a>(step: Step<'_>, reply: Value<'a>) -> Result<Option<Value<'a>>> {
    let code = reply.get("status").and_then(|s| s.as_number());
    if !step.dns() && code == Some("404") {
        return Ok(None);
    }
    if code != Some("200") {
        return Err("provider lookup failed");
    }
    let obj = reply.get("body").ok_or(IO)?;
    if !step.dns() {
        return Ok(Some(obj));
    }
    cloudflare::observed(obj)
}

impl<R: BufRead, W: Write> Session<'_, R, W> {
    fn get<'b>(&mut self, buf: &'b mut Reply, kind: &str, url: &str) -> Result<Value<'b>> {
        if let Some(driver) = self.driver {
            let n = driver.exchange(url, None, &mut buf.bytes)?;
            return parse(buf.bytes.get_mut(..n).ok_or(IO)?, &mut buf.tokens);
        }
        writeln!(
            self.output,
            r#"{{"type":"request","method":"GET","kind":"{kind}","url":"{url}"}}"#
        )
        .and_then(|()| self.output.flush())
        .map_err(|_| IO)?;
        buf.read(&mut self.input)
    }

    fn post<'b>(&mut self, buf: &'b mut Reply, r: &Resource<'_>) -> Result<Value<'b>> {
        if let Some(driver) = self.driver {
            let n = driver.exchange(r.create, Some(r.body), &mut buf.bytes)?;
            return parse(buf.bytes.get_mut(..n).ok_or(IO)?, &mut buf.tokens);
        }
        writeln!(
            self.output,
            r#"{{"type":"request","method":"POST","kind":"{}","url":"{}","body":{}}}"#,
            r.kind, r.create, r.body
        )
        .and_then(|()| self.output.flush())
        .map_err(|_| IO)?;
        buf.read(&mut self.input)
    }

    fn bind_image(&mut self, current: u64) -> Result<()> {
        if self.image.is_some_and(|prior| prior != current) {
            return Err(CONFLICT);
        }
        self.image = Some(current);
        Ok(())
    }

    fn operation_done(
        &mut self,
        step: Step<'_>,
        r: &Resource<'_>,
        body: Value<'_>,
    ) -> Result<bool> {
        if step == Step::Image {
            if field(body, "operationType")? != "insert"
                || !resource::link(field(body, "targetLink")?, r.read)
            {
                return Err(CONFLICT);
            }
            self.bind_image(id(body, "targetId")?)?;
        }
        completed(body)
    }

    fn create(&mut self, buf: &mut Reply, step: Step<'_>, r: &Resource<'_>) -> Result<()> {
        let reply = self.post(buf, r)?;
        if !matches!(
            reply.get("status").and_then(|s| s.as_number()),
            Some("200" | "201")
        ) {
            return Err("creation unconfirmed, inspect state before retry");
        }
        let body = reply.get("body").ok_or(IO)?;
        if step.dns() {
            if body.get("success").and_then(|s| s.as_bool()) != Some(true) {
                return Err("DNS creation unconfirmed");
            }
            return Ok(());
        }
        if self.operation_done(step, r, body)? {
            return Ok(());
        }
        let name = field(body, "name")?;
        let scope = if r.kind == "attach-schedule" {
            r.create.split_once("/disks/").ok_or(IO)?.0
        } else {
            r.create.rsplit_once('/').ok_or(IO)?.0
        };
        let mut path = [0; 512];
        let url = operation_url(scope, name, &mut path)?;
        let expected = url.rsplit_once('/').ok_or(IO)?.1;
        let start = std::time::Instant::now();
        for _ in 0..450 {
            if self.driver.is_some() {
                std::thread::sleep(std::time::Duration::from_secs(2));
                if start.elapsed().as_secs() >= 900 {
                    break;
                }
            }
            let reply = self.get(buf, "operation", url)?;
            let body = reply.get("body").ok_or(IO)?;
            if reply.get("status").and_then(|s| s.as_number()) != Some("200")
                || field(body, "name")? != expected
            {
                return Err("unconfirmed cloud operation");
            }
            if self.operation_done(step, r, body)? {
                return Ok(());
            }
        }
        Err(WAIT)
    }

    fn verify(&mut self, step: Step<'_>, r: &Resource<'_>, v: Value<'_>) -> Result<()> {
        let mut bytes = [0; 2048];
        let body = bytes.get_mut(..r.body.len()).ok_or(IO)?;
        body.copy_from_slice(r.body.as_bytes());
        if !resource::compatible(step, parse(body, &mut [Token::EMPTY; 256])?, v) {
            return Err(CONFLICT);
        }
        match step {
            Step::Schedule => {
                let current = id(v, "id")?;
                if self.policy.is_some_and(|prior| prior != current) {
                    return Err(CONFLICT);
                }
                self.policy = Some(current);
                let policy = v.get("snapshotSchedulePolicy").ok_or(CONFLICT)?;
                let schedule = policy.get("schedule").ok_or(CONFLICT)?;
                if field(v, "status")? != "READY"
                    || schedule.get("hourlySchedule").is_some()
                    || schedule.get("weeklySchedule").is_some()
                    || policy.get("snapshotProperties").is_some_and(|props| {
                        props.as_object().is_none()
                            || props
                                .get("guestFlush")
                                .is_some_and(|f| f.as_bool() != Some(false))
                            || props
                                .get("storageLocations")
                                .is_some_and(|l| l.as_array().map(|a| a.len()) != Some(0))
                    })
                {
                    return Err(CONFLICT);
                }
            }
            Step::Subnet => {
                if v.get("state")
                    .is_some_and(|state| state.as_str() != Some("READY"))
                {
                    return Err(WAIT);
                }
                if v.get("purpose")
                    .is_some_and(|p| p.as_str() != Some("PRIVATE"))
                    || ((v.get("state").is_none() || v.get("gatewayAddress").is_some())
                        && field(v, "gatewayAddress")? != "10.42.0.1")
                {
                    return Err(CONFLICT);
                }
            }
            Step::Address => {
                if v.get("ipVersion")
                    .is_some_and(|version| version.as_str() != Some("IPV4"))
                {
                    return Err(CONFLICT);
                }
                let users = v.get("users").and_then(|a| a.as_array());
                self.in_use = match field(v, "status")? {
                    "RESERVED"
                        if v.get("users").is_none() || users.is_some_and(|a| a.len() == 0) =>
                    {
                        false
                    }
                    "IN_USE" => {
                        let mut a = users.ok_or(CONFLICT)?;
                        let url = a.next().and_then(|v| v.as_str()).ok_or(CONFLICT)?;
                        let mut tmp = Storage::EMPTY;
                        let expected = Step::Instance.resource(self.profile, None, &mut tmp)?.read;
                        if a.len() != 0
                            || !(url == expected
                                || url.strip_prefix("https://www.googleapis.com/").is_some_and(
                                    |suffix| {
                                        Some(suffix)
                                            == expected
                                                .strip_prefix("https://compute.googleapis.com/")
                                    },
                                ))
                        {
                            return Err(CONFLICT);
                        }
                        true
                    }
                    "RESERVING" => return Err(WAIT),
                    _ => return Err(CONFLICT),
                };
                let ip = field(v, "address")?
                    .parse()
                    .map_err(|_| "invalid static address")?;
                self.address = Some(ip);
            }
            Step::Image
            | Step::Disk
            | Step::Snapshot(_)
            | Step::RecoveryDisk(_)
            | Step::DailyDisk(..) => {
                if field(v, "status")? != "READY" {
                    return Err(WAIT);
                }
                match step {
                    Step::Image => {
                        if id(v, "diskSizeGb")? != u64::from(self.profile.disk_gib()) {
                            return Err("image and requested disk sizes differ");
                        }
                        self.bind_image(id(v, "id")?)?;
                    }
                    Step::Disk => {
                        if self.image.is_some() && self.image != Some(id(v, "sourceImageId")?) {
                            return Err(CONFLICT);
                        }
                        self.disk = Some(id(v, "id")?);
                        self.used_disk = used_disk(v);
                    }
                    Step::Snapshot(_) => {
                        if self.disk.is_some() && self.disk != Some(id(v, "sourceDiskId")?) {
                            return Err(CONFLICT);
                        }
                        self.snapshot = Some(id(v, "id")?);
                    }
                    Step::RecoveryDisk(_) | Step::DailyDisk(..) => {
                        if self.snapshot != Some(id(v, "sourceSnapshotId")?) || used_disk(v) {
                            return Err(CONFLICT);
                        }
                    }
                    _ => return Err(CONFLICT),
                }
            }
            Step::Ssh | Step::Web => {
                if v.get("disabled")
                    .is_some_and(|x| x.as_bool() != Some(false))
                    || ["sourceTags", "sourceServiceAccounts", "denied"]
                        .iter()
                        .any(|k| v.get(k).is_some())
                {
                    return Err(CONFLICT);
                }
            }
            Step::Instance if field(v, "status")? != "RUNNING" => {
                return Err("instance not running")
            }
            _ => {}
        }
        Ok(())
    }

    fn inspect(&mut self, buf: &mut Reply, step: Step<'_>, r: &Resource<'_>) -> Result<bool> {
        if let Some(obj) = observed(step, self.get(buf, r.kind, r.read)?)? {
            self.verify(step, r, obj)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn ensure(
        &mut self,
        buf: &mut Reply,
        p: &Profile<'_>,
        step: Step<'_>,
        intent: Intent,
    ) -> Result<()> {
        if (step.dns() || step == Step::Instance) && self.address.is_none() {
            return Err("no address");
        }
        let mut storage = Storage::EMPTY;
        let r = step.resource(p, self.address, &mut storage)?;
        if self.inspect(buf, step, &r)? {
            if intent == Intent::CreateOnly {
                return Err("deployment name already in use");
            }
            return Ok(());
        }
        if intent == Intent::Read {
            return Err("required resource missing");
        }
        if step == Step::Instance && (self.used_disk || self.in_use) {
            return Err("refusing to boot a previously attached disk");
        }
        self.create(buf, step, &r)?;
        let obj = observed(step, self.get(buf, r.kind, r.read)?)?.ok_or("creation not visible")?;
        self.verify(step, &r, obj)
    }

    fn zone(&mut self, buf: &mut Reply, p: &Profile<'_>) -> Result<()> {
        let mut path = [0; 128];
        let zone = p.dns.as_ref().ok_or("no DNS provider")?;
        let reply = self.get(buf, "zone", zone.url(&mut path)?)?;
        zone.verify(p.forge.domain, reply)
    }
}

pub(crate) fn run(
    p: &Profile<'_>,
    args: &[&str],
    input: impl BufRead,
    output: &mut impl Write,
    driver: Option<&super::cloud::Driver<'_>>,
) -> Result<()> {
    if matches!(args, ["preflight", "dns"] | ["publish", _]) && p.dns.is_none() {
        return Err("publication requires production DNS");
    }
    if args == ["provision-fresh"] && (driver.is_none() || p.environment != "rehearsal") {
        return Err("expected a fresh rehearsal");
    }
    let mut session = Session {
        profile: p,
        driver,
        in_use: false,
        input,
        output,
        address: None,
        disk: None,
        used_disk: false,
        snapshot: None,
        policy: None,
        image: None,
    };
    let buf = &mut Reply {
        bytes: [0; 65537],
        tokens: [Token::EMPTY; 4096],
    };
    match args {
        ["preflight"] | ["preflight", "dns"] => session.preflight(buf, p, args.len() == 2),
        ["status"] | ["provision"] | ["provision-fresh"] | ["publish", _] => {
            // A surviving web rule means the machine could have been published.
            // Reconciliation must never resurrect a fenced writer.
            let mut storage = Storage::EMPTY;
            let intent = if matches!(args, ["provision" | "provision-fresh"]) {
                let web =
                    session.inspect(buf, Step::Web, &Step::Web.resource(p, None, &mut storage)?)?;
                if args == ["provision-fresh"] {
                    if web {
                        return Err("expected a fresh rehearsal");
                    }
                    Intent::CreateOnly
                } else if web {
                    Intent::Read
                } else {
                    Intent::Reconcile
                }
            } else {
                Intent::Read
            };
            for &step in PROVISION {
                session.ensure(buf, p, step, intent)?;
            }
            if !session.in_use {
                let reserved = session.address;
                session.ensure(buf, p, Step::Address, Intent::Read)?;
                if !session.in_use || session.address != reserved {
                    return Err("address binding not confirmed");
                }
            }
            let address = session.address.ok_or("address missing")?;
            if let ["publish", expected] = args {
                if expected.parse::<Ipv4Addr>().ok() != Some(address) {
                    return Err("address changed");
                }
                session.zone(buf, p)?;
                // Check the name before opening the firewall, then read again before the insert.
                let mut storage = Storage::EMPTY;
                let review = Step::Review.resource(p, Some(address), &mut storage)?;
                session.inspect(buf, Step::Review, &review)?;
                for &step in PUBLISH {
                    session.ensure(buf, p, step, Intent::Reconcile)?;
                }
            }
            let backup = if args == ["status"] && p.environment == "production" {
                Some(session.backup(buf, p)?)
            } else {
                None
            };
            write!(
                session.output,
                r#"{{"type":"verified","machine":"{}","address":"{address}","dns_verified":{}"#,
                p.name(),
                matches!(args, ["publish", _])
            )
            .map_err(|_| IO)?;
            if let Some(backup) = backup {
                if let Some(why) = backup.warning {
                    eprintln!("td-infra: WARNING, daily backup {}: {why}", backup.state);
                }
                write!(session.output, r#","backup":{backup}"#).map_err(|_| IO)?;
            }
            writeln!(session.output, "}}").map_err(|_| IO)
        }
        ["schedule"] => session.schedule(buf, p),
        ["schedule-status"] => session.schedule_status(buf, p),
        ["recover-daily", name, snapshot, disk, policy] => {
            session.recover_daily(buf, p, name, [snapshot, disk, policy])
        }
        ["snapshot", tag] | ["recover", tag] => {
            let recover = matches!(args, ["recover", _]);
            let snapshot = Step::Snapshot(tag);
            let mut tmp = Storage::EMPTY;
            snapshot.resource(p, None, &mut tmp)?;
            if !recover {
                session.ensure(buf, p, Step::Disk, Intent::Read)?;
            }
            session.ensure(
                buf,
                p,
                snapshot,
                if recover {
                    Intent::Read
                } else {
                    Intent::Reconcile
                },
            )?;
            if recover {
                session.ensure(buf, p, Step::RecoveryDisk(tag), Intent::Reconcile)?;
            }
            writeln!(
                session.output,
                r#"{{"type":"verified","backup":"{tag}","recovery_disk":{recover}}}"#
            )
            .map_err(|_| IO)
        }
        _ => Err("invalid exchange, see --help"),
    }
}
