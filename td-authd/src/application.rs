//! Fixed application execution after root-owned deployment admission.

use crate::launch;
use crate::{allocation, message_in};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long one wait for the check looks before draining its stderr again.
const READ_STEP: Duration = Duration::from_millis(10);
// An application account is the workload account ledger's.
use crate::workload_accounts::{
    self, Kind, APPLICATION_UIDS, RENDER_PROBE_BYTES, RENDER_PROBE_ENV, WORKLOAD_UIDS,
};

/// One fixed td-firstboot run root asks before it acts for a workload: its
/// verb, the fixed words between the owner and the name, the prefix of its
/// one reply line, its bound, and the uids that line may name.
pub(crate) struct Check {
    /// What the check admits, as its errors name it.
    what: &'static str,
    verb: &'static str,
    words: &'static [&'static str],
    reply: &'static str,
    deadline: Duration,
    uid: fn(&dyn allocation::Reservations, &str) -> Result<u32, String>,
}

/// The read-only launch admission: an active application's ledger account.
const LAUNCH: Check = Check {
    what: "application",
    verb: "check-launch-application",
    words: &[],
    reply: "TD-LAUNCH-APPLICATION-CHECK-OK\t",
    deadline: Duration::from_secs(2),
    uid: service_uid,
};

/// An install's allocation (td-authd/DESIGN.md, "Application cache
/// operation"): a declared Flathub application's ledger account, added
/// when absent, its home, cgroup and runtime directory prepared. Its bound
/// covers synced writes and cgroup setup under the principal lock, which
/// another allocation may hold.
const ALLOCATE: Check = Check {
    what: "application",
    verb: "allocate-application",
    words: &[],
    reply: "TD-APPLICATION-ALLOCATED\t",
    deadline: Duration::from_secs(30),
    uid: service_uid,
};

/// A sandbox's account, allocated when td-sandbox creates the sandbox
/// through the workspace intake (td-authd/DESIGN.md, "Workload account
/// ledger"): its ledger row added from 98304 up when absent, or the
/// existing one returned, with its empty home and its delegation. The
/// intake's one path to a new row.
pub(crate) const ALLOCATE_SANDBOX: Check = Check {
    what: "sandbox",
    verb: "allocate-workload",
    words: &["sandbox"],
    reply: "TD-WORKLOAD-ALLOCATED\t",
    deadline: Duration::from_secs(30),
    uid: workload_uid_in,
};

/// A sandbox's account prepared for a launch (td-authd/DESIGN.md,
/// "Workspace launch intake"): its existing ledger row returned, never one
/// added, its home's mode restored and its cgroup delegation, which the
/// volatile hierarchy loses at shutdown, created again when absent, under
/// the principal lock. The same bound as an application's allocation, for
/// the same synced writes and lock.
pub(crate) const PREPARE_SANDBOX: Check = Check {
    what: "sandbox",
    verb: "prepare-workload",
    words: &["sandbox"],
    reply: "TD-WORKLOAD-PREPARED\t",
    deadline: Duration::from_secs(30),
    uid: workload_uid_in,
};

/// A td-agent workspace slot's account, allocated when td-agent creates
/// the slot through the workspace intake, as a sandbox's is: its ledger row
/// added from 98304 up when absent, or the existing one returned, with its
/// empty home, its scratch tree and its delegation.
pub(crate) const ALLOCATE_WORKSPACE: Check = Check {
    what: "workspace",
    verb: "allocate-workload",
    words: &["workspace"],
    reply: "TD-WORKLOAD-ALLOCATED\t",
    deadline: Duration::from_secs(30),
    uid: workload_uid_in,
};

/// A workspace slot's account prepared for its first instance of a boot
/// or a deletion, as a sandbox's is for each launch.
pub(crate) const PREPARE_WORKSPACE: Check = Check {
    what: "workspace",
    verb: "prepare-workload",
    words: &["workspace"],
    reply: "TD-WORKLOAD-PREPARED\t",
    deadline: Duration::from_secs(30),
    uid: workload_uid_in,
};

struct Request<'a> {
    owner: u32,
    name: &'a str,
    probe: Option<&'a str>,
    arguments: &'a [String],
}

fn decimal(
    admission: &dyn allocation::Reservations,
    text: &str,
    range: std::ops::RangeInclusive<u32>,
    what: &str,
) -> Result<u32, String> {
    let value = text
        .parse::<u32>()
        .map_err(|_| message_in(admission, format_args!("invalid {what} identity")))?;
    if !range.contains(&value) {
        return Err(message_in(
            admission,
            format_args!("{what} identity is outside the supported range"),
        ));
    }
    if !crate::workload_accounts::canonical_decimal(text) {
        return Err(message_in(
            admission,
            format_args!("noncanonical {what} identity"),
        ));
    }
    Ok(value)
}

impl<'a> Request<'a> {
    fn parse(
        admission: &dyn allocation::Reservations,
        arguments: &'a [String],
    ) -> Result<Self, String> {
        let request = Self::parse_exec(admission, arguments)?;
        if request.probe.is_some() {
            return Err(message_in(
                admission,
                format_args!("application start requires direct mode"),
            ));
        }
        Ok(request)
    }

    fn parse_exec(
        admission: &dyn allocation::Reservations,
        arguments: &'a [String],
    ) -> Result<Self, String> {
        let [owner, name, mode, separator, rest @ ..] = arguments else {
            return Err(message_in(
                admission,
                format_args!("application launch requires OWNER APP direct -- ARG..."),
            ));
        };
        let owner = decimal(admission, owner, 1000..=1000, "application")?;
        let probe = match mode.as_str() {
            "direct" => None,
            value
                if name == "firefox" && workload_accounts::valid_render_probe(value.as_bytes()) =>
            {
                Some(value)
            }
            _ => {
                return Err(message_in(
                    admission,
                    format_args!("invalid application launch mode"),
                ))
            }
        };
        if separator != "--"
            || !crate::consent::application_name(name)
            || rest.len() > 128
            || rest.iter().any(|arg| arg.contains('\0'))
            || rest
                .iter()
                .try_fold(0usize, |n, arg| {
                    n.checked_add(arg.len()).and_then(|n| n.checked_add(1))
                })
                .is_none_or(|n| n > 32768)
        {
            return Err(message_in(
                admission,
                format_args!("invalid application launch arguments"),
            ));
        }
        Ok(Self {
            owner,
            name,
            probe,
            arguments: rest,
        })
    }

    fn helper(&self, uid: u32) -> Command {
        let mut command = Command::new("/bin/td-login");
        command.args(["exec-service-as", &format!("tda{uid}"), "--"]);
        command
            .args([
                "/bin/td-authd",
                "application-exec",
                &uid.to_string(),
                &self.owner.to_string(),
                self.name,
                self.probe.unwrap_or("direct"),
                "--",
            ])
            .args(self.arguments);
        command
    }

    /// td-jail selects the application by its argv[0], so the launch needs
    /// no `/bin/APP` link.
    fn application(&self, uid: u32) -> Result<Command, String> {
        let home = format!("/var/lib/td/applications/{uid}");
        let user = format!("tda{uid}");
        let mut command = Command::new("/bin/td-jail");
        command
            .arg0(self.name)
            .args(self.arguments)
            .env_clear()
            .current_dir("/")
            .env("HOME", home)
            .env("USER", &user)
            .env("LOGNAME", &user)
            .env("SHELL", "/bin/false")
            .env("PATH", "/bin")
            .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
        if let Some(probe) = self.probe {
            command.env(RENDER_PROBE_ENV, probe);
        }
        Ok(command)
    }

    fn render_group(&self) -> bool {
        self.name == "web" || self.probe.is_some()
    }
}

struct CheckedChild(Child);
impl Drop for CheckedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An application's own account, never the human's.
fn service_uid(admission: &dyn allocation::Reservations, text: &str) -> Result<u32, String> {
    decimal(admission, text, APPLICATION_UIDS, "application")
}

/// A sandbox's or workspace's account, never the human's or an
/// application's.
pub(crate) fn workload_uid_in(
    admission: &dyn allocation::Reservations,
    text: &str,
) -> Result<u32, String> {
    decimal(admission, text, WORKLOAD_UIDS, "workload")
}

fn reply_uid(
    admission: &dyn allocation::Reservations,
    check: &Check,
    text: &str,
) -> Result<u32, String> {
    let number = text
        .strip_prefix(check.reply)
        .and_then(|s| s.strip_suffix('\n'))
        .ok_or_else(|| {
            message_in(
                admission,
                format_args!("invalid {} admission response", check.what),
            )
        })?;
    (check.uid)(admission, number)
}

pub(crate) fn admit(
    admission: &dyn allocation::Reservations,
    check: &Check,
    owner: u32,
    name: &str,
) -> Result<u32, String> {
    let mut digits = [0; 10];
    let owner =
        allocation::format_into(&mut digits, format_args!("{owner}")).map_err(|_| String::new())?;
    let mut command = Command::new("/bin/td-firstboot");
    command
        .arg(check.verb)
        .arg(owner)
        .args(check.words)
        .arg(name);
    checked_reply(
        admission,
        command,
        check.what,
        format_args!("td-firstboot {}", check.verb),
        check.deadline,
        &mut [0; 97],
        |text| reply_uid(admission, check, text),
    )
}

fn firefox_probe<'a>(
    admission: &dyn allocation::Reservations,
    uid: u32,
    storage: &'a mut [u8; RENDER_PROBE_BYTES + 1],
) -> Result<&'a str, String> {
    let mut account = [0; 13];
    let account = allocation::format_into(&mut account, format_args!("tda{uid}"))
        .map_err(|_| String::new())?;
    let mut command = Command::new("/bin/td-login");
    command.args([
        "exec-service-as",
        account,
        "--",
        "/bin/td-jail",
        "--probe-firefox-gl",
    ]);
    checked_reply(
        admission,
        command,
        "Firefox graphics",
        format_args!("Firefox graphics probe"),
        LAUNCH.deadline,
        storage,
        |text| {
            if workload_accounts::valid_render_probe(text.as_bytes()) {
                Ok(text)
            } else {
                Err(message_in(
                    admission,
                    format_args!("invalid graphics probe response"),
                ))
            }
        },
    )
}

fn checked_reply<'a, T>(
    admission: &dyn allocation::Reservations,
    mut command: Command,
    what: &str,
    description: std::fmt::Arguments<'_>,
    timeout: Duration,
    storage: &'a mut [u8],
    parse: impl FnOnce(&'a str) -> Result<T, String>,
) -> Result<T, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| message_in(admission, format_args!("{what} check deadline overflow")))?;
    let (parent, child) =
        UnixStream::pair().map_err(|e| message_in(admission, format_args!("{e}")))?;
    let (mut said, said_end) = crate::stderr_tail::Tail::pair()
        .map_err(|why| allocation::string_in(admission, why).unwrap_or_default())?;
    let mut checking = CheckedChild(
        command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(child)))
            .stderr(Stdio::from(said_end))
            .spawn()
            .map_err(|e| message_in(admission, format_args!("start {description}: {e}")))?,
    );
    // Drop the retained child endpoints before waiting for EOF.
    drop(command);
    let checked = (|| {
        let reply = read_reply(admission, storage, parent, deadline, &mut said, what)?;
        loop {
            said.drain();
            if Instant::now() >= deadline {
                return Err(message_in(
                    admission,
                    format_args!("{description} timed out"),
                ));
            }
            match checking
                .0
                .try_wait()
                .map_err(|e| message_in(admission, format_args!("{e}")))?
            {
                Some(status) if status.success() => {
                    let text = std::str::from_utf8(reply).map_err(|_| {
                        message_in(admission, format_args!("invalid {what} admission encoding"))
                    })?;
                    return parse(text);
                }
                Some(status) => {
                    return Err(message_in(
                        admission,
                        format_args!("{description} failed: {status}"),
                    ))
                }
                None => std::thread::sleep(READ_STEP),
            }
        }
    })();
    checked.map_err(|mut why: String| {
        if !why.is_empty() {
            said.append_said(admission, &mut why);
        }
        why
    })
}

/// Reads the check's reply, draining `said` between reads so a check that
/// writes its stderr full never stalls the reply.
fn read_reply<'a>(
    admission: &dyn allocation::Reservations,
    storage: &'a mut [u8],
    mut parent: UnixStream,
    deadline: Instant,
    said: &mut crate::stderr_tail::Tail,
    what: &str,
) -> Result<&'a [u8], String> {
    let mut used = 0;
    loop {
        said.drain();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(message_in(
                admission,
                format_args!("{what} admission reply timed out"),
            ));
        }
        if used >= storage.len() {
            let limit = storage.len().saturating_sub(1);
            let mut buffer = [0; 96];
            let message = allocation::format_into(
                &mut buffer,
                format_args!("{what} admission response exceeded {limit} bytes"),
            )
            .map_err(|_| String::new())?;
            return Err(allocation::string_in(admission, message).unwrap_or_default());
        }
        parent
            .set_read_timeout(Some(remaining.min(READ_STEP)))
            .map_err(|e| message_in(admission, format_args!("{e}")))?;
        match parent.read(storage.get_mut(used..).ok_or_else(String::new)?) {
            Ok(0) => return storage.get(..used).ok_or_else(String::new),
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                return Err(message_in(
                    admission,
                    format_args!("{what} admission reply: {e}"),
                ))
            }
        }
    }
}

pub(crate) fn admitted_uid(
    admission: &dyn allocation::Reservations,
    name: &str,
) -> Result<u32, String> {
    if !crate::consent::application_name(name) {
        return Err(message_in(
            admission,
            format_args!("invalid application name"),
        ));
    }
    admit(admission, &LAUNCH, 1000, name)
}

/// The account td-firstboot allocates, or finds, for the declared Flathub
/// application `name` that an install is about to fetch.
pub(crate) fn allocated_uid(
    admission: &dyn allocation::Reservations,
    name: &str,
) -> Result<u32, String> {
    if !crate::consent::application_name(name) {
        return Err(message_in(
            admission,
            format_args!("invalid application name"),
        ));
    }
    admit(admission, &ALLOCATE, 1000, name)
}

pub(crate) fn start(
    admission: &dyn allocation::Reservations,
    arguments: &[String],
) -> Result<(), String> {
    let mut storage = [0; RENDER_PROBE_BYTES + 1];
    let mut request = Request::parse(admission, arguments)?;
    launch::require_launch_startup()
        .map_err(|e| message_in(admission, format_args!("application startup: {e}")))?;
    let uid = admit(admission, &LAUNCH, request.owner, request.name)?;
    if workload_accounts::browser_keys(request.name, uid) {
        grant_security_keys()
            .map_err(|e| message_in(admission, format_args!("grant USB security keys: {e}")))?;
    }
    // Publish only this application's explicit grants before its first process.
    crate::grant_views::publish(admission, Kind::Application, request.name, uid)?;
    if request.name == "firefox" {
        match firefox_probe(admission, uid, &mut storage) {
            Ok(probe) => request.probe = Some(probe),
            Err(why) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "td-authd: Firefox using software rendering: {why}"
                );
            }
        }
    }
    // No root log or inherited descriptor reaches the credential helper or
    // application.
    let error = request
        .helper(uid)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .exec();
    Err(message_in(
        admission,
        format_args!("exec application credential helper: {error}"),
    ))
}

/// Only the two admitted browser launches get the fixed group's device grant.
fn grant_security_keys() -> std::io::Result<()> {
    use crate::hid_descriptor::BROWSER_KEY_GROUP;
    const _: () = assert!(workload_accounts::BROWSER_KEY_GID == BROWSER_KEY_GROUP);
    use std::fs::Permissions;
    use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};

    for index in 0..=u8::MAX {
        let Some((node, _, _)) = crate::security_key::open(index)? else {
            continue;
        };
        let meta = node.metadata()?;
        if MetadataExt::gid(&meta) != BROWSER_KEY_GROUP {
            fchown(&node, None, Some(BROWSER_KEY_GROUP))?;
        }
        if meta.mode() & 0o7777 != 0o660 {
            node.set_permissions(Permissions::from_mode(0o660))?;
        }
        // If unplug raced the update, restore the unlinked node's mode.
        if node.metadata()?.nlink() == 0 {
            node.set_permissions(Permissions::from_mode(0o000))?;
        }
    }
    Ok(())
}

fn process_record<'a>(
    admission: &dyn allocation::Reservations,
    path: &std::path::Path,
    storage: &'a mut [u8; 8193],
) -> Result<&'a str, String> {
    let diagnostic = |e: std::io::Error| {
        allocation::format_in(admission, format_args!("{e}")).unwrap_or_default()
    };
    let mut file = File::open(path).map_err(diagnostic)?;
    let mut used = 0;
    loop {
        let spare = storage
            .get_mut(used..)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                allocation::string_in(admission, "application process record exceeds its bound")
                    .unwrap_or_default()
            })?;
        match file.read(spare) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(diagnostic(e)),
        }
    }
    std::str::from_utf8(storage.get(..used).ok_or_else(String::new)?)
        .map_err(|_| diagnostic(std::io::ErrorKind::InvalidData.into()))
}

/// Check the two bounded proc records of this process before executing or
/// emptying a workload. The extra byte distinguishes the limit from EOF.
pub(crate) fn check_process(
    admission: &dyn allocation::Reservations,
    uid: u32,
) -> Result<(), String> {
    check_launch_process(admission, uid, false, false)
}

fn check_launch_process(
    admission: &dyn allocation::Reservations,
    uid: u32,
    render: bool,
    keys: bool,
) -> Result<(), String> {
    require_process(
        admission,
        uid,
        render,
        keys,
        process_record(
            admission,
            std::path::Path::new("/proc/self/status"),
            &mut [0; 8193],
        )?,
        process_record(
            admission,
            std::path::Path::new("/proc/self/cgroup"),
            &mut [0; 8193],
        )?,
    )
}

/// The process about to exec a workload's jail: `uid` in every column with
/// only the granted groups, no capability, and in its account's session leaf, the
/// ledger account's delegation, which td-login placed it in.
fn require_process(
    admission: &dyn allocation::Reservations,
    uid: u32,
    render: bool,
    keys: bool,
    status: &str,
    cgroup: &str,
) -> Result<(), String> {
    let what = if WORKLOAD_UIDS.contains(&uid) {
        "workload"
    } else {
        "application"
    };
    let diagnostic =
        |args: std::fmt::Arguments<'_>| allocation::format_in(admission, args).unwrap_or_default();
    let mut digits = [0; 10];
    let expected =
        allocation::format_into(&mut digits, format_args!("{uid}")).map_err(|_| String::new())?;
    for key in ["Uid:", "Gid:"] {
        let values = status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .ok_or_else(|| diagnostic(format_args!("{what} process lacks identity fields")))?;
        if !values.split_ascii_whitespace().eq([expected; 4]) {
            return Err(diagnostic(format_args!(
                "{what} process has the wrong credentials"
            )));
        }
    }
    if ((render || keys) && !APPLICATION_UIDS.contains(&uid))
        || !workload_accounts::application_groups_match(status, uid, render, keys)
    {
        return Err(diagnostic(format_args!(
            "{what} process has extra or missing groups"
        )));
    }
    for key in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
        if status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            != Some("0000000000000000")
        {
            return Err(diagnostic(format_args!(
                "{what} process retained capabilities"
            )));
        }
    }
    // Exactly `0::/DELEGATION/session` and a newline.
    let leaf = cgroup
        .strip_prefix("0::/")
        .and_then(|rest| rest.strip_suffix("/session\n"));
    let delegation = crate::workload_accounts::delegation(uid)
        .ok_or_else(|| diagnostic(format_args!("the process has no session delegation")))?;
    let mut component = [0; 32];
    let inside = leaf
        == Some(
            allocation::format_into(&mut component, format_args!("{delegation}"))
                .map_err(|_| String::new())?,
        );
    if !inside {
        return Err(diagnostic(format_args!(
            "{what} process is outside its assigned session cgroup"
        )));
    }
    Ok(())
}

pub(crate) fn exec(
    admission: &dyn allocation::Reservations,
    arguments: &[String],
) -> Result<(), String> {
    let (uid, rest) = arguments.split_first().ok_or_else(|| {
        message_in(
            admission,
            format_args!("application-exec requires UID and request"),
        )
    })?;
    let uid = service_uid(admission, uid)?;
    let request = Request::parse_exec(admission, rest)?;
    check_launch_process(
        admission,
        uid,
        request.render_group(),
        workload_accounts::browser_keys(request.name, uid),
    )?;
    Err(message_in(
        admission,
        format_args!("exec application: {}", request.application(uid)?.exec()),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    static UNLIMITED: allocation::Alloc = allocation::Alloc::UNLIMITED;

    use super::*;

    /// The launcher, the shared consent codec and the ledger agree on what
    /// an application uid is; a uid past the ledger's range is no launch.
    #[test]
    fn every_application_uid_check_is_the_ledgers_range() {
        assert_eq!(crate::consent::APPLICATION_UIDS, APPLICATION_UIDS);
        assert_eq!(service_uid(&allocation::Alloc::new(0), "65536"), Ok(65536));
        assert_eq!(
            service_uid(&allocation::Alloc::new(0), "bad").unwrap_err(),
            ""
        );
        assert_eq!(service_uid(&UNLIMITED, "98303"), Ok(98303));
        for text in ["65535", "98304", "131071", "2147483647"] {
            assert!(
                !service_uid(&UNLIMITED, text).unwrap_err().is_empty(),
                "{text}"
            );
        }
    }

    fn request() -> Vec<String> {
        ["1000", "mail", "direct", "--", "literal;argument"]
            .map(str::to_string)
            .to_vec()
    }

    #[test]
    fn only_web_requires_the_group_without_a_firefox_probe() {
        for name in ["web", "mail", "news", "firefox"] {
            let args = ["1000", name, "direct", "--"].map(str::to_string);
            let request = Request::parse(&UNLIMITED, &args).unwrap();
            assert_eq!(request.render_group(), name == "web");
            assert!(request
                .application(65540)
                .unwrap()
                .get_envs()
                .all(|(key, _)| key != RENDER_PROBE_ENV));
        }
    }

    #[test]
    fn only_the_internal_firefox_request_can_carry_the_render_comparison() {
        let probe = "a".repeat(176);
        let args = ["1000", "firefox", &probe, "--", "literal;argument"].map(str::to_string);
        assert!(Request::parse(&UNLIMITED, &args).is_err());
        let request = Request::parse_exec(&UNLIMITED, &args).unwrap();
        let command = request.application(65536).unwrap();
        assert!(command.get_envs().any(|(name, value)| {
            name == "TD_FIREFOX_RENDER" && value == Some(std::ffi::OsStr::new(&probe))
        }));
        assert!(command.get_args().eq(["literal;argument"]));
        assert_eq!(
            request.helper(65536).get_args().nth(8).unwrap(),
            probe.as_str()
        );
        for (index, bad) in [(1, "mail"), (2, "bogus"), (0, "1001"), (3, "-")] {
            let mut invalid = args.clone();
            *invalid.get_mut(index).unwrap() = bad.into();
            assert!(Request::parse_exec(&UNLIMITED, &invalid).is_err());
        }
    }

    #[test]
    fn validator_reply_requires_eof_and_rejects_overflow_or_trailing_records() {
        let zero = allocation::Alloc::new(0);
        assert_eq!(Request::parse(&zero, &[]).err().unwrap(), "");
        assert_eq!(allocated_uid(&zero, "!").unwrap_err(), "");
        assert_eq!(reply_uid(&zero, &LAUNCH, "invalid").unwrap_err(), "");
        for (bytes, attempts) in [
            (b"TD-LAUNCH-APPLICATION-CHECK-OK\t65537\n".as_slice(), 0),
            (&[b'x'; 97], 0),
            (&[b'x'; 97], 1),
            (&[b'x'; 97], 2),
            (b"TD-LAUNCH-APPLICATION-CHECK-OK\t65537\nextra", 0),
        ] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(bytes).unwrap();
            drop(writer);
            let mut storage = [0; 97];
            let result = read_reply(
                &allocation::Alloc::new(attempts),
                &mut storage,
                reader,
                Instant::now() + Duration::from_secs(1),
                &mut said(),
                "application",
            );
            if bytes.len() > 96 {
                let error = result.unwrap_err();
                if attempts == 0 {
                    assert!(error.is_empty());
                } else {
                    assert_eq!(error, "application admission response exceeded 96 bytes");
                }
            } else {
                let result = result.unwrap();
                assert_eq!(
                    reply_uid(&UNLIMITED, &LAUNCH, std::str::from_utf8(result).unwrap()).is_ok(),
                    !bytes.ends_with(b"extra")
                );
            }
        }
    }

    /// A stderr tail whose child end is already closed.
    fn said() -> crate::stderr_tail::Tail {
        crate::stderr_tail::Tail::pair().unwrap().0
    }

    #[test]
    fn graphics_reply_is_bounded_separately_from_firstboot() {
        for size in [175, 176, 177] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            writer.write_all(&vec![b'a'; size]).unwrap();
            drop(writer);
            let mut storage = [0; RENDER_PROBE_BYTES + 1];
            let read = read_reply(
                &UNLIMITED,
                &mut storage,
                reader,
                Instant::now() + Duration::from_secs(1),
                &mut said(),
                "Firefox graphics",
            );
            assert_eq!(read.is_err(), size > 176);
            assert_eq!(
                read.is_ok_and(workload_accounts::valid_render_probe),
                size == 176
            );
        }
    }

    #[test]
    fn trickling_validator_bytes_spend_one_deadline_and_a_retained_writer_times_out() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            for _ in 0..100 {
                if writer.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let begin = Instant::now();
        let error = read_reply(
            &UNLIMITED,
            &mut [0; 97],
            reader,
            begin + Duration::from_millis(40),
            &mut said(),
            "application",
        )
        .unwrap_err();
        assert!(error.contains("timed out"));
        assert!(begin.elapsed() < Duration::from_secs(1));
        worker.join().unwrap();
        let (reader, mut retained) = UnixStream::pair().unwrap();
        retained
            .write_all(b"TD-LAUNCH-APPLICATION-CHECK-OK\t65537\n")
            .unwrap();
        assert!(read_reply(
            &UNLIMITED,
            &mut [0; 97],
            reader,
            Instant::now() + Duration::from_millis(20),
            &mut said(),
            "application"
        )
        .unwrap_err()
        .contains("timed out"));
    }

    #[test]
    fn failed_admission_guard_kills_and_reaps_its_owned_validator() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "application::tests::validator_sleep_fixture",
                "--ignored",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let child = CheckedChild(child);
        drop(child);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    #[ignore = "exec-only validator owned and reaped by its parent test"]
    fn validator_sleep_fixture() {
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn typed_launch_preserves_literal_arguments_and_fixes_program_and_account() {
        let arguments = request();
        let request = Request::parse(&UNLIMITED, &arguments).unwrap();
        let helper = request.helper(65537);
        assert_eq!(helper.get_program(), "/bin/td-login");
        assert_eq!(
            helper
                .get_args()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "exec-service-as",
                "tda65537",
                "--",
                "/bin/td-authd",
                "application-exec",
                "65537",
                "1000",
                "mail",
                "direct",
                "--",
                "literal;argument"
            ]
        );
        let command = request.application(65537).unwrap();
        assert_eq!(command.get_program(), "/bin/td-jail");
        assert_eq!(
            command
                .get_args()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["literal;argument"]
        );
        // std exposes no argv[0] getter; its Debug output, not a stable
        // format, shows a replaced one as `[PROGRAM] "ARGV0"`.
        assert!(format!("{command:?}").ends_with(r#"["/bin/td-jail"] "mail" "literal;argument""#));
        assert!(command
            .get_envs()
            .all(|(key, _)| key != "TD_CONTROL_SOCKET"));
    }

    #[test]
    fn request_rejects_identity_paths_modes_and_oversized_arguments() {
        for (index, value) in [
            (0, "01000"),
            (0, "1001"),
            (1, "../mail"),
            (1, "Mail"),
            (1, ""),
            (2, "shell"),
            (2, "terminal"),
            (3, "arguments"),
        ] {
            let mut wrong = request();
            *wrong.get_mut(index).unwrap() = value.into();
            assert!(Request::parse(&UNLIMITED, &wrong).is_err());
        }
        let mut wrong = request();
        wrong.push("x".repeat(32768));
        assert!(Request::parse(&UNLIMITED, &wrong).is_err());
        wrong = request();
        wrong.push("embedded\0byte".into());
        assert!(Request::parse(&UNLIMITED, &wrong).is_err());
        wrong = request();
        wrong.extend(std::iter::repeat_n("x".into(), 129));
        assert!(Request::parse(&UNLIMITED, &wrong).is_err());
    }

    #[test]
    fn a_human_uid_is_never_an_application_launch_identity() {
        assert!(reply_uid(
            &UNLIMITED,
            &LAUNCH,
            "TD-LAUNCH-APPLICATION-CHECK-OK\t1000\n"
        )
        .is_err());
        let status = "Uid: 1000 1000 1000 1000\nGid: 1000 1000 1000 1000\nGroups: 1000\nCapInh: 0000000000000000\nCapPrm: 0000000000000000\nCapEff: 0000000000000000\nCapAmb: 0000000000000000\n";
        for cgroup in ["0::/td-user-1000/session\n", "0::/td-app-1000/session\n"] {
            assert!(require_process(&UNLIMITED, 1000, false, false, status, cgroup).is_err());
            assert!(require_process(
                &UNLIMITED,
                1000,
                false,
                false,
                &status.replace("Gid: 1000", "Gid: 0"),
                cgroup
            )
            .is_err());
        }
        let mut args = vec!["1000".to_owned()];
        args.extend(request());
        assert!(exec(&UNLIMITED, &args).is_err());
    }

    #[test]
    fn replies_are_one_exact_bounded_canonical_application_identity() {
        assert_eq!(
            reply_uid(
                &UNLIMITED,
                &LAUNCH,
                "TD-LAUNCH-APPLICATION-CHECK-OK\t65537\n"
            )
            .unwrap(),
            65537
        );
        for text in [
            "65537\n",
            "TD-LAUNCH-APPLICATION-CHECK-OK\t1001\n",
            "TD-LAUNCH-APPLICATION-CHECK-OK\t065537\n",
            "TD-LAUNCH-APPLICATION-CHECK-OK\t65537\nextra",
            "TD-APPLICATION-ALLOCATED\t65537\n",
        ] {
            assert!(reply_uid(&UNLIMITED, &LAUNCH, text).is_err(), "{text:?}");
        }
    }

    /// An allocation names the account td-firstboot made or found, which is
    /// always an application's own: never the human, nor a launch's reply.
    #[test]
    fn an_allocation_reply_names_one_application_account() {
        assert_eq!(ALLOCATE.verb, "allocate-application");
        assert_eq!(
            reply_uid(&UNLIMITED, &ALLOCATE, "TD-APPLICATION-ALLOCATED\t66560\n").unwrap(),
            66560
        );
        for text in [
            "TD-APPLICATION-ALLOCATED\t1000\n",
            "TD-APPLICATION-ALLOCATED\t98304\n",
            "TD-APPLICATION-ALLOCATED\t066560\n",
            "TD-APPLICATION-ALLOCATED\t66560\nextra",
            "TD-LAUNCH-APPLICATION-CHECK-OK\t66560\n",
        ] {
            assert!(reply_uid(&UNLIMITED, &ALLOCATE, text).is_err(), "{text:?}");
        }
    }

    /// A sandbox's launch asks td-firstboot to prepare its existing row,
    /// whose reply names a sandbox's or workspace's account and nothing
    /// else.
    #[test]
    fn a_sandbox_preparation_reply_names_one_workload_account() {
        assert_eq!(PREPARE_SANDBOX.verb, "prepare-workload");
        assert_eq!(PREPARE_SANDBOX.words, ["sandbox"]);
        assert_eq!(
            reply_uid(
                &UNLIMITED,
                &PREPARE_SANDBOX,
                "TD-WORKLOAD-PREPARED\t98304\n"
            )
            .unwrap(),
            98304
        );
        for text in [
            "TD-WORKLOAD-PREPARED\t1000\n",
            "TD-WORKLOAD-PREPARED\t65536\n",
            "TD-WORKLOAD-PREPARED\t131072\n",
            "TD-WORKLOAD-PREPARED\t098304\n",
            "TD-WORKLOAD-ALLOCATED\t98304\n",
            "TD-APPLICATION-ALLOCATED\t98304\n",
        ] {
            let refused = reply_uid(&UNLIMITED, &PREPARE_SANDBOX, text).unwrap_err();
            assert!(!refused.contains("application"), "{text:?}: {refused}");
        }
    }

    /// Creating a sandbox asks td-firstboot to allocate its row, whose
    /// reply names a sandbox's or workspace's account and nothing else;
    /// it is the one Check whose verb adds a workload row.
    #[test]
    fn a_sandbox_allocation_reply_names_one_workload_account() {
        assert_eq!(ALLOCATE_SANDBOX.verb, "allocate-workload");
        assert_eq!(ALLOCATE_SANDBOX.words, ["sandbox"]);
        assert_eq!(
            reply_uid(
                &UNLIMITED,
                &ALLOCATE_SANDBOX,
                "TD-WORKLOAD-ALLOCATED\t98304\n"
            )
            .unwrap(),
            98304
        );
        for text in [
            "TD-WORKLOAD-ALLOCATED\t1000\n",
            "TD-WORKLOAD-ALLOCATED\t65536\n",
            "TD-WORKLOAD-ALLOCATED\t098304\n",
            "TD-WORKLOAD-PREPARED\t98304\n",
            "TD-APPLICATION-ALLOCATED\t98304\n",
        ] {
            assert!(
                reply_uid(&UNLIMITED, &ALLOCATE_SANDBOX, text).is_err(),
                "{text:?}"
            );
        }
        for check in [&LAUNCH, &ALLOCATE, &PREPARE_SANDBOX] {
            assert_ne!(check.verb, "allocate-workload");
        }
    }

    #[test]
    fn process_records_are_bounded_and_credentials_need_no_heap() {
        let tmp = crate::test_temp::TempDir::new("td-process-record").unwrap();
        let path = tmp.path().join("record");
        let zero = allocation::Alloc::new(0);
        assert_eq!(workload_uid_in(&zero, "98304").unwrap(), 98304);
        assert!(workload_uid_in(&zero, "098304").unwrap_err().is_empty());
        let mut storage = [0; 8193];
        assert!(process_record(&zero, &path, &mut storage)
            .unwrap_err()
            .is_empty());
        for n in [0, 8192, 8193] {
            std::fs::write(&path, vec![b'x'; n]).unwrap();
            let result = process_record(&zero, &path, &mut storage);
            if n == 8193 {
                assert!(result.unwrap_err().is_empty());
                assert_eq!(
                    process_record(&UNLIMITED, &path, &mut storage).unwrap_err(),
                    "application process record exceeds its bound"
                );
            } else {
                assert_eq!(result.unwrap().len(), n);
            }
        }
        std::fs::write(&path, [0xff]).unwrap();
        assert!(process_record(&zero, &path, &mut storage)
            .unwrap_err()
            .is_empty());
        assert!(require_process(&zero, 98304, false, false, "", "")
            .unwrap_err()
            .is_empty());
    }
    /// A sandbox's account runs its jail from its own workload leaf.
    #[test]
    fn a_workload_process_is_in_its_own_delegation() {
        let status = "Uid: 98304 98304 98304 98304\nGid: 98304 98304 98304 98304\nGroups: 98304\nCapInh: 0000000000000000\nCapPrm: 0000000000000000\nCapEff: 0000000000000000\nCapAmb: 0000000000000000\n";
        require_process(
            &allocation::Alloc::new(0),
            98304,
            false,
            false,
            status,
            "0::/td-workload-98304/session\n",
        )
        .unwrap();
        let render = status.replace("Groups: 98304", "Groups: 983 98304");
        assert!(require_process(
            &UNLIMITED,
            98304,
            true,
            false,
            &render,
            "0::/td-workload-98304/session\n"
        )
        .is_err());
        for membership in [
            "0::/td-app-98304/session\n",
            "0::/td-workload-98305/session\n",
            "0::/td-user-1000/session\n",
        ] {
            let refused =
                require_process(&UNLIMITED, 98304, false, false, status, membership).unwrap_err();
            assert_eq!(
                refused,
                "workload process is outside its assigned session cgroup"
            );
        }
        // A uid outside the ledger has no delegation at all.
        let other = status.replace("98304", "200000");
        assert!(require_process(
            &UNLIMITED,
            200000,
            false,
            false,
            &other,
            "0::/td-app-200000/session\n"
        )
        .is_err());
    }

    #[test]
    fn credential_or_placement_mismatch_refuses_before_application_exec() {
        let status="Uid: 65537 65537 65537 65537\nGid: 65537 65537 65537 65537\nGroups: 65537\nCapInh: 0000000000000000\nCapPrm: 0000000000000000\nCapEff: 0000000000000000\nCapAmb: 0000000000000000\n";
        let leaf = "0::/td-app-65537/session\n";
        let browser = status
            .replace("65537", "65540")
            .replace("Groups: 65540", "Groups: 978 983 65540");
        let web_leaf = leaf.replace("65537", "65540");
        require_process(&UNLIMITED, 65540, true, true, &browser, &web_leaf).unwrap();
        assert!(require_process(&UNLIMITED, 65540, true, false, &browser, &web_leaf).is_err());
        assert!(require_process(
            &UNLIMITED,
            65540,
            true,
            true,
            &browser.replace("978 ", ""),
            &web_leaf
        )
        .is_err());
        let render = status.replace("Groups: 65537", "Groups: 983 65537");
        require_process(&UNLIMITED, 65537, false, false, status, leaf).unwrap();
        require_process(&UNLIMITED, 65537, true, false, &render, leaf).unwrap();
        assert!(require_process(&UNLIMITED, 65537, true, false, status, leaf).is_err());
        assert!(require_process(&UNLIMITED, 65537, false, false, &render, leaf).is_err());
        assert!(require_process(&UNLIMITED, 65537, true, false, &render, "0::/\n").is_err());
        for membership in [
            "0::/td-app-65536/session\n",
            "0::/td-user-1000/session\n",
            "0::/\n",
        ] {
            assert!(require_process(&UNLIMITED, 65537, false, false, status, membership).is_err());
        }
        for wrong in [
            status.replace("Uid: 65537", "Uid: 0"),
            status.replace("Groups: 65537", "Groups: 65537 0"),
            status.replace("CapEff: 0000000000000000", "CapEff: 0000000000000001"),
        ] {
            assert!(require_process(
                &UNLIMITED,
                65537,
                false,
                false,
                &wrong,
                "0::/td-app-65537/session\n"
            )
            .is_err());
        }
    }
}
