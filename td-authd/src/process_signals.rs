//! One requester's observed process set, held from admission to delivery.
use crate::workload_accounts::{self as accounts, Kind};
use crate::{allocation, refused};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::process::Command;

pub(crate) const FRAME: usize = 9000;
const MEMBERS: usize = 256;

struct Member {
    pid: u32,
    parent: u32,
    directory: File,
}

pub(crate) struct Plan {
    members: Vec<Member>,
    uid: u32,
    kind: Kind,
    summary: String,
    reply: UnixStream,
    cursor: usize,
    deadline: Option<std::time::Instant>,
}

fn number(value: Option<&str>) -> Result<u32, String> {
    value
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| "invalid signal process field".into())
}

fn record<'a>(directory: &File, leaf: &str, buffer: &'a mut [u8]) -> Result<&'a [u8], String> {
    let fd = directory.as_raw_fd();
    let mut path = [0; 64];
    let path = allocation::format_into(&mut path, format_args!("/proc/self/fd/{fd}/{leaf}"))
        .map_err(|_| String::new())?;
    let mut file = File::open(path).map_err(|_| "signal member exited")?;
    let mut size = 0;
    loop {
        let remaining = buffer
            .get_mut(size..)
            .filter(|tail| !tail.is_empty())
            .ok_or("process record exceeds bound")?;
        match file.read(remaining) {
            Ok(0) => return buffer.get(..size).ok_or_else(String::new),
            Ok(count) => size += count,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("signal member record unavailable".into()),
        }
    }
}

fn field<'a>(status: &'a [u8], prefix: &str) -> Result<&'a str, String> {
    let bytes = status
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(prefix.as_bytes()))
        .ok_or("missing process identity")?;
    std::str::from_utf8(bytes)
        .map(str::trim)
        .map_err(|_| "invalid process identity".into())
}

fn in_workload(cgroup: &str, uid: u32, kind: Kind, name: &str) -> Result<bool, String> {
    let delegation = accounts::delegation(uid).ok_or("target has no workload account")?;
    let mut prefix = [0; 64];
    let prefix = allocation::format_into(&mut prefix, format_args!("0::/{delegation}/"))
        .map_err(|_| String::new())?;
    let Some(leaf) = cgroup
        .strip_prefix(prefix)
        .and_then(|path| path.strip_suffix('\n'))
    else {
        return Ok(false);
    };
    Ok(match kind {
        Kind::Sandbox => matches!(leaf, "session" | "builders"),
        Kind::Workspace => leaf == "session",
        Kind::Application => leaf.rsplit_once('-').is_some_and(|(app, suffix)| {
            app == name
                && suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        }),
    })
}

impl Plan {
    pub fn prepare(
        admission: &allocation::Alloc,
        body: &[u8],
        stream: &UnixStream,
        requester: i32,
    ) -> Result<Self, String> {
        Self::prepare_in(admission, body, stream, requester, "/proc", accounts::load)
    }

    pub(super) fn prepare_in(
        admission: &allocation::Alloc,
        body: &[u8],
        stream: &UnixStream,
        requester: i32,
        proc_root: &str,
        ledger: impl FnOnce() -> Result<accounts::Ledger, String>,
    ) -> Result<Self, String> {
        let input = std::str::from_utf8(body).map_err(|_| "invalid signal request")?;
        let mut words = input.split_ascii_whitespace();
        let signal = words.next().ok_or("missing signal")?;
        let scope = words.next().ok_or("missing scope")?;
        let selected_pid = number(words.next())?;
        let count = input.split_ascii_whitespace().skip(3).count();
        if count > MEMBERS {
            return Err("invalid signal set".into());
        }
        let mut members: Vec<Member> =
            allocation::with_capacity_in(admission, count).map_err(refused)?;
        let mut account = None;
        // A validated cgroup contains only the delegation, a bounded account
        // name, a 16-digit instance suffix, and their separators.
        let mut instance = [0; accounts::MAX_NAME_BYTES + 64];
        let mut instance_len = 0;
        let ledger = ledger()?;
        let mut buffer = [0; 65537];
        let mut path = [0; 4096];
        for pair in words {
            let (pid, inode) = pair.split_once('.').ok_or("invalid signal member")?;
            let pid = number(Some(pid))?;
            let inode = inode.parse::<u64>().map_err(|_| "invalid signal inode")?;
            if pid <= 1 || members.len() >= MEMBERS || members.iter().any(|m| m.pid == pid) {
                return Err("invalid signal set".into());
            }
            let path = allocation::format_into(&mut path, format_args!("{proc_root}/{pid}"))
                .map_err(|_| "signal member exited")?;
            let directory = File::open(path).map_err(|_| "signal member exited")?;
            if directory
                .metadata()
                .map_err(|_| "signal member exited")?
                .ino()
                != inode
            {
                return Err("signal member changed".into());
            }
            let status = record(&directory, "status", &mut buffer)?;
            let uid = number(field(status, "Uid:")?.split_ascii_whitespace().next())?;
            if !field(status, "Uid:")?
                .split_ascii_whitespace()
                .map(|v| v.parse::<u32>().ok())
                .eq([Some(uid); 4])
            {
                return Err("signal member credentials changed".into());
            }
            if account.is_some_and(|other| other != uid) {
                return Err("signal set spans workload accounts".into());
            }
            account = Some(uid);
            let mut ns = field(status, "NStgid:")?.split_ascii_whitespace();
            if number(ns.next())? != pid
                || ns
                    .next()
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_none_or(|pid| pid <= 1)
                || ns.any(|n| n.parse::<u32>().ok().is_none_or(|pid| pid <= 1))
            {
                return Err("signal target must be an ordinary jailed process".into());
            }
            let (kind, name) = [Kind::Application, Kind::Sandbox, Kind::Workspace]
                .into_iter()
                .find_map(|kind| ledger.name(kind, uid).map(|name| (kind, name)))
                .ok_or("unknown workload account")?;
            let parent = number(Some(field(status, "PPid:")?))?;
            let bytes = record(
                &directory,
                "cgroup",
                buffer.get_mut(..8193).ok_or("process record buffer")?,
            )?;
            let cgroup = std::str::from_utf8(bytes).map_err(|_| "invalid process cgroup")?;
            if !in_workload(cgroup, uid, kind, name)? {
                return Err("signal set leaves its workload instance".into());
            }
            if members.is_empty() {
                instance_len = cgroup.len();
                instance
                    .get_mut(..instance_len)
                    .ok_or("invalid process cgroup")?
                    .copy_from_slice(cgroup.as_bytes());
            } else if instance.get(..instance_len) != Some(cgroup.as_bytes()) {
                return Err("signal set leaves its workload instance".into());
            }
            allocation::push_in(
                admission,
                &mut members,
                Member {
                    pid,
                    parent,
                    directory,
                },
            )
            .map_err(refused)?;
        }
        let uid = account.ok_or("empty signal set")?;
        let (kind, name) = [Kind::Application, Kind::Sandbox, Kind::Workspace]
            .into_iter()
            .find_map(|k| ledger.name(k, uid).map(|name| (k, name)))
            .ok_or("unknown workload account")?;
        let mut summary = [0; 256];
        let summary = allocation::format_into(
            &mut summary,
            format_args!(
                "{signal} {} {name} {selected_pid} {scope} {} {requester}",
                kind.as_str(),
                members.len()
            ),
        )
        .map_err(|_| "invalid signal selection")?;
        if !crate::consent::process_signal_summary(summary)
            || !members.iter().any(|m| m.pid == selected_pid)
        {
            return Err("invalid signal selection".into());
        }
        // Strict ordering proves every parent link reaches the one selected
        // root. Re-read each link after *all* directories have been pinned.
        let parent_first = matches!(signal, "SIGSTOP" | "SIGCONT");
        for (index, member) in members
            .iter()
            .enumerate()
            .filter(|(_, m)| m.pid != selected_pid)
        {
            let parent_index = members
                .iter()
                .position(|m| m.pid == member.parent)
                .ok_or("signal set leaves the selected subtree")?;
            let status = record(&member.directory, "status", &mut buffer)?;
            if parent_index == index
                || (parent_index < index) != parent_first
                || number(Some(field(status, "PPid:")?))? != member.parent
            {
                return Err("signal subtree changed or is out of order".into());
            }
        }
        Ok(Self {
            members,
            uid,
            kind,
            summary: allocation::string_in(admission, summary).map_err(refused)?,
            cursor: 0,
            deadline: None,
            reply: stream
                .try_clone()
                .map_err(|_| "signal result channel unavailable")?,
        })
    }

    pub fn summary(&self) -> &str {
        &self.summary
    }

    fn command(&self) -> Result<Command, String> {
        let prefix = if self.kind == Kind::Application {
            "tda"
        } else {
            "tdw"
        };
        let mut account = [0; 16];
        let account = allocation::format_into(&mut account, format_args!("{prefix}{}", self.uid))
            .map_err(|_| String::new())?;
        let signal = self.summary.split_once(' ').ok_or("missing signal")?.0;
        let mut command = Command::new("/bin/td-login");
        command.args([
            "exec-service-as",
            account,
            "--",
            "/bin/td-taskmgr",
            "--deliver-workload-signal",
            signal,
        ]);
        Ok(command)
    }

    pub fn approve(&mut self) -> Result<(), String> {
        self.deadline = Some(
            std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(90))
                .ok_or("signal deadline overflow")?,
        );
        Ok(())
    }

    pub fn advance(
        &mut self,
        helper: &mut Option<crate::inspection::Inspection>,
    ) -> Result<Option<bool>, String> {
        let deadline = self.deadline.ok_or("signal set has no approval")?;
        if std::time::Instant::now() >= deadline {
            if let Some(running) = helper.take() {
                running.reap_within(std::time::Duration::from_millis(20));
            }
            return Ok(Some(false));
        }
        let result = if let Some(running) = helper {
            let result = match running.finished() {
                Ok(None) => return Ok(None),
                Ok(Some(Some(bytes))) => match bytes.as_slice() {
                    [b @ (b'S' | b'X' | b'P' | b'E')] => *b,
                    _ => b'?',
                },
                _ => b'?',
            };
            *helper = None;
            result
        } else {
            let Some(member) = self.members.get(self.cursor) else {
                return Ok(Some(true));
            };
            let launch = || {
                crate::inspection::Inspection::with_process_directory(
                    self.command()?,
                    member
                        .directory
                        .try_clone()
                        .map_err(|_| "signal member unavailable")?,
                )
            };
            match launch() {
                Ok(running) => {
                    *helper = Some(running);
                    return Ok(None);
                }
                Err(_) => b'?',
            }
        };
        if self.reply.write_all(&[result]).is_err() {
            return Ok(Some(false));
        }
        self.cursor += 1;
        if self.cursor == self.members.len() {
            return Ok(Some(true));
        }
        Ok(None)
    }
    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        self.deadline = Some(std::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_reviewed_set_pins_one_workload_and_preserves_each_result() {
        let tree = crate::test_temp::TempDir::new("signal-plan").unwrap();
        let (server, _client) = UnixStream::pair().unwrap();
        let uid = 98304;
        let member = |pid, parent, local_pid, uid| {
            let dir = tree.path().join(format!("{pid}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("status"),
                format!(
                    "Uid:\t{uid} {uid} {uid} {uid}\nNStgid:\t{pid} {local_pid}\nPPid:\t{parent}\n"
                ),
            )
            .unwrap();
            std::fs::write(
                dir.join("cgroup"),
                format!("0::/td-workload-{uid}/session\n"),
            )
            .unwrap();
            format!("{pid}.{}", dir.metadata().unwrap().ino())
        };
        let selected_member = member(20, 10, 2, uid);
        let child = member(21, 20, 3, uid);
        let sibling = member(22, 10, 4, uid);
        let init = member(19, 10, 1, uid);
        let foreign = member(23, 20, 4, uid + 1);
        let admission = allocation::Alloc::UNLIMITED;
        let prepare = |signal, scope, members| {
            Plan::prepare_in(
                &admission,
                format!("{signal} {scope} 20 {members}").as_bytes(),
                &server,
                100,
                tree.path().to_str().unwrap(),
                || accounts::Ledger::parse("td-accounts-v1\nsandbox\tdemo\t98304\n"),
            )
        };
        let body = format!("SIGTERM subtree 20 {child} {selected_member}");
        for limit in 0..=2 {
            let plan = Plan::prepare_in(
                &allocation::Alloc::new(limit),
                body.as_bytes(),
                &server,
                100,
                tree.path().to_str().unwrap(),
                || accounts::Ledger::parse("td-accounts-v1\nsandbox\tdemo\t98304\n"),
            );
            if limit < 2 {
                assert_eq!(plan.err().as_deref(), Some(""));
            } else {
                assert_eq!(
                    plan.unwrap().summary(),
                    "SIGTERM sandbox demo 20 subtree 2 100"
                );
            }
        }
        let mut plan = prepare("SIGTERM", "subtree", format!("{child} {selected_member}")).unwrap();
        assert_eq!(plan.summary(), "SIGTERM sandbox demo 20 subtree 2 100");
        let cmd = plan.command().unwrap();
        let args = cmd
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "exec-service-as",
                "tdw98304",
                "--",
                "/bin/td-taskmgr",
                "--deliver-workload-signal",
                "SIGTERM",
            ]
        );
        assert!(prepare("SIGSTOP", "subtree", format!("{selected_member} {child}")).is_ok());
        assert!(prepare("SIGTERM", "selected", selected_member.clone()).is_ok());
        for members in [
            format!("{child} {selected_member}"),
            format!("{sibling} {selected_member}"),
            format!("{init} {selected_member}"),
            format!("{foreign} {selected_member}"),
            format!("{child} 20.1"),
        ] {
            assert!(prepare("SIGSTOP", "subtree", members).is_err());
        }
        assert!(prepare("SIGKILL", "selected", format!("{child} {selected_member}")).is_err());
        let builders = "0::/td-workload-98304/builders\n";
        std::fs::write(tree.path().join("20/cgroup"), builders).unwrap();
        assert!(prepare("SIGTERM", "selected", selected_member.clone()).is_ok());
        assert!(prepare("SIGTERM", "subtree", format!("{child} {selected_member}")).is_err());
        std::fs::write(tree.path().join("21/cgroup"), builders).unwrap();
        assert!(prepare("SIGTERM", "subtree", format!("{child} {selected_member}")).is_ok());
        assert!(!in_workload(builders, uid, Kind::Workspace, "agent-1").unwrap());
        assert!(!in_workload(
            "0::/td-workload-98304/builders/sub\n",
            uid,
            Kind::Sandbox,
            "demo"
        )
        .unwrap());
        assert!(plan.advance(&mut None).is_err());
        plan.approve().unwrap();
    }

    #[test]
    fn packaged_processes_must_share_the_registered_application_instance() {
        let tree = crate::test_temp::TempDir::new("signal-packaged").unwrap();
        let (server, _client) = UnixStream::pair().unwrap();
        let mut members = Vec::new();
        for (pid, parent) in [(22, 20), (20, 10)] {
            let dir = tree.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            let mut status = b"Name:\tbin\xff\n".to_vec();
            status.extend_from_slice(
                format!("Uid: 65536 65536 65536 65536\nNStgid: {pid} 2\nPPid: {parent}\n")
                    .as_bytes(),
            );
            std::fs::write(dir.join("status"), status).unwrap();
            std::fs::write(
                dir.join("cgroup"),
                "0::/td-app-65536/firefox-0123456789abcdef\n",
            )
            .unwrap();
            members.push(format!("{pid}.{}", dir.metadata().unwrap().ino()));
        }
        let frame = format!("SIGTERM subtree 20 {}", members.join(" "));
        let admission = allocation::Alloc::UNLIMITED;
        let prepare = || {
            Plan::prepare_in(
                &admission,
                frame.as_bytes(),
                &server,
                100,
                tree.path().to_str().unwrap(),
                || accounts::Ledger::parse("td-accounts-v1\napplication\tfirefox\t65536\n"),
            )
        };
        assert_eq!(
            prepare().unwrap().summary(),
            "SIGTERM application firefox 20 subtree 2 100"
        );
        for path in [
            "firefox-abcdef0123456789",
            "mail-0123456789abcdef",
            "session",
        ] {
            std::fs::write(
                tree.path().join("22/cgroup"),
                format!("0::/td-app-65536/{path}\n"),
            )
            .unwrap();
            assert!(prepare().is_err());
        }
    }
}
