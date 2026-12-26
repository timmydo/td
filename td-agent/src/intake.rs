//! The client for root's workspace slots and instance launches. Root owns
//! accounts and specs; this client sends only a slot, argv and directory plan.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::jail::Policy;
use crate::workload_accounts as accounts;
use crate::workload_grants::{self as grants, Role};
use crate::workspace_intake::{accepted, query_name, refusal, untouched, Answer};

pub use crate::workspace_intake::LOG;

const MAX_REQUEST: usize = 64 * 1024;
const MAX_ARGUMENTS: usize = 128;

fn allocation<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// A validated name from the fixed conversation or review pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot<'a>(&'a str);

impl<'a> Slot<'a> {
    pub fn parse(name: &'a str) -> io::Result<Self> {
        accounts::workspace_slot(name)
            .map(|_| Self(name))
            .ok_or_else(|| io::Error::other("invalid workspace slot"))
    }

    pub fn name(self) -> &'a str {
        self.0
    }
}

/// Root's view of a slot; a held slot must never be silently recycled.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Absent,
    Free(u32),
    Held(u32),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Created {
    Ready(u32),
    Held,
}

/// Root's refusal of a request about one slot. Any other failure is the
/// intake's: no answer, or one that is none.
#[derive(Debug)]
pub struct Refusal {
    pub why: io::Error,
    /// Root says that the slot's files are all there.
    pub untouched: bool,
}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        refusal.why
    }
}

fn taken<'a>(
    admission: &impl td_alloc::Reservations,
    answer: Answer<'a>,
) -> Result<&'a str, Refusal> {
    match answer {
        Answer::Ok(rest) => Ok(rest),
        Answer::Refused(reason) => Err(Refusal {
            why: refusal(admission, reason),
            untouched: untouched(reason).is_some(),
        }),
    }
}

/// What the answer to a status request says of the slot.
pub fn state(
    admission: &impl td_alloc::Reservations,
    answer: Answer<'_>,
) -> io::Result<Result<Status, Refusal>> {
    match taken(admission, answer) {
        Ok(text) => status(text).map(Ok),
        Err(refusal) => Ok(Err(refusal)),
    }
}

/// What the answer to a deletion says of it.
pub fn deleted(
    admission: &impl td_alloc::Reservations,
    answer: Answer<'_>,
) -> io::Result<Result<(), Refusal>> {
    match taken(admission, answer) {
        Ok("") => Ok(Ok(())),
        Ok(_) => Err(amiss()),
        Err(refusal) => Ok(Err(refusal)),
    }
}

/// Connects only to td's root intake. No launch or slot operation falls
/// back to a local jail or to an unconfined process.
pub struct Root<'a> {
    transport: crate::workspace_intake::Root<'a, MAX_REQUEST>,
}

impl Default for Root<'_> {
    fn default() -> Self {
        Self {
            transport: crate::workspace_intake::Root {
                patience: std::time::Duration::from_secs(10),
                ..crate::workspace_intake::Root::new()
            },
        }
    }
}

impl Root<'_> {
    pub fn create(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Created> {
        match query_name(
            admission,
            &self.transport,
            "workspace create",
            slot.name(),
            reply,
        )? {
            Answer::Refused(reason) if reason == crate::workspace_intake::EXISTS => {
                Ok(Created::Held)
            }
            answer => uid(accepted(admission, answer)?).map(Created::Ready),
        }
    }

    pub fn status(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<Status, Refusal>> {
        let answer = query_name(
            admission,
            &self.transport,
            "workspace status",
            slot.name(),
            reply,
        )?;
        state(admission, answer)
    }

    pub fn delete(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        reply: &mut Vec<u8>,
    ) -> io::Result<Result<(), Refusal>> {
        let answer = query_name(
            admission,
            &self.transport,
            "workspace delete",
            slot.name(),
            reply,
        )?;
        deleted(admission, answer)
    }

    /// `home` is the human's canonical home, not the account's private
    /// home. Policy directories must already be canonical and admitted by
    /// workspace preparation. Root repeats admission and publishes views.
    /// The returned stream begins at the tool host's first byte, not at
    /// the intake answer; `ok` alone is not evidence the tool host started.
    pub fn launch(
        &self,
        admission: &impl td_alloc::Reservations,
        slot: Slot<'_>,
        home: &Path,
        policy: &Policy,
        arguments: &[String],
    ) -> io::Result<UnixStream> {
        self.transport.launch(
            admission,
            &launch_request(admission, slot, home, policy, arguments)?,
        )
    }
}

fn amiss() -> io::Error {
    io::Error::other("root's workspace intake answered amiss")
}

fn uid(text: &str) -> io::Result<u32> {
    text.strip_suffix('\n')
        .filter(|number| accounts::canonical_decimal(number))
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|number| accounts::WORKLOAD_UIDS.contains(number))
        .ok_or_else(amiss)
}

fn status(text: &str) -> io::Result<Status> {
    if text == "absent\n" {
        return Ok(Status::Absent);
    }
    let (state, number) = text.split_once(' ').ok_or_else(amiss)?;
    let uid = uid(number)?;
    match state {
        "free" => Ok(Status::Free(uid)),
        "held" => Ok(Status::Held(uid)),
        _ => Err(amiss()),
    }
}

pub(crate) fn launch_request(
    admission: &impl td_alloc::Reservations,
    slot: Slot<'_>,
    home: &Path,
    policy: &Policy,
    arguments: &[String],
) -> io::Result<String> {
    let runtime = policy.runtime.as_deref().unwrap_or("native");
    if policy.runtime.as_ref().is_some_and(|name| {
        !policy.development || crate::flathub_app::flathub_runtime(name).is_none()
    }) {
        return Err(io::Error::other("invalid runtime for workspace profile"));
    }
    if arguments.is_empty()
        || arguments.len() > MAX_ARGUMENTS
        || arguments.first().is_some_and(String::is_empty)
        || arguments.iter().any(|word| word.contains('\0'))
    {
        return Err(io::Error::other("invalid workspace entry arguments"));
    }
    let home = home
        .to_str()
        .filter(|home| home.starts_with('/') && *home != "/" && !home.ends_with('/'))
        .ok_or_else(|| io::Error::other("workspace needs the human's canonical home"))?;
    let mut entries: [Option<(Role, &str)>; grants::MAX_DIRECTORIES] =
        [None; grants::MAX_DIRECTORIES];
    for (role, paths) in [
        (Role::Worktree, &policy.worktrees),
        (Role::Checkout, &policy.checkouts),
        (Role::Repository, &policy.repositories),
        (Role::Read, &policy.objects),
        (Role::Read, &policy.read),
        (Role::Write, &policy.write),
    ] {
        for path in paths {
            let relative = path
                .to_str()
                .and_then(|path| path.strip_prefix(home))
                .and_then(|path| path.strip_prefix('/'))
                .ok_or_else(|| {
                    io::Error::other("workspace directory is outside the human's home")
                })?;
            grants::validate_role(role, relative.as_bytes()).map_err(io::Error::other)?;
            let invalid = || io::Error::other("workspace directories overlap or exceed 32");
            if entries
                .iter()
                .flatten()
                .any(|(_, other)| grants::overlapping(other, relative))
            {
                return Err(invalid());
            }
            let slot = entries
                .iter_mut()
                .find(|slot| slot.is_none())
                .ok_or_else(invalid)?;
            *slot = Some((role, relative));
        }
    }
    let trailer = || {
        entries
            .iter()
            .flatten()
            .flat_map(|(role, path)| [role.as_str(), " ", *path, "\n"])
            .chain(["end\n"])
    };
    let trailer_bytes = trailer().fold(0usize, |n, part| n.saturating_add(part.len()));
    let mut request = crate::workspace_intake::command_line(
        admission,
        &[
            "workspace",
            "launch",
            slot.name(),
            if policy.development {
                "development"
            } else {
                "isolated"
            },
            runtime,
        ],
        arguments,
        trailer_bytes,
        MAX_REQUEST,
        "workspace launch exceeds 64 KiB",
    )?;
    for part in trailer() {
        td_alloc::push_str_in(admission, &mut request, part).map_err(allocation)?;
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    fn policy() -> Policy {
        Policy {
            account: None,
            development: true,
            home: "/irrelevant/private-home".into(),
            scratch: vec!["/irrelevant/scratch".into()],
            worktrees: vec!["/home/test/src/my project".into()],
            checkouts: vec![],
            repositories: vec![],
            objects: vec![],
            read: vec![],
            write: vec![],
            directory: None,
            runtime: None,
            sandbox: None,
        }
    }

    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn request(policy: &Policy, args: &[String]) -> io::Result<String> {
        launch_request(
            &UNLIMITED,
            Slot::parse("agent-1")?,
            Path::new("/home/test"),
            policy,
            args,
        )
    }

    #[test]
    fn slots_and_account_answers_are_exact() -> io::Result<()> {
        for name in ["agent-1", "agent-960", "review-1", "review-64"] {
            assert_eq!(Slot::parse(name)?.name(), name);
        }
        for name in [
            "agent-0",
            "agent-961",
            "agent-01",
            "review-65",
            "default",
            "agent-1\n",
        ] {
            assert!(Slot::parse(name).is_err(), "{name}");
        }
        assert_eq!(status("absent\n")?, Status::Absent);
        assert_eq!(status("free 98304\n")?, Status::Free(98304));
        assert_eq!(status("held 131071\n")?, Status::Held(131071));
        for text in [
            "free 0\n",
            "free 1000\n",
            "free 098304\n",
            "held 131072\n",
            "free 98304",
            "absent\nmore\n",
            "gone 98304\n",
        ] {
            assert!(status(text).is_err(), "{text}");
        }
        Ok(())
    }

    #[test]
    fn launch_encodes_arguments_and_all_directory_roles() -> io::Result<()> {
        let mut p = policy();
        p.checkouts.push("/home/test/src/checkout".into());
        p.repositories
            .push("/home/test/.local/share/td-agent/ws/w/r.git".into());
        p.objects
            .push("/home/test/.local/share/td-agent/store/s.git/objects".into());
        p.read.push("/home/test/Documents".into());
        p.write.push("/home/test/output".into());
        assert_eq!(request(&p, &["tool-host".into(), "a b\nλ".into(), String::new()])?,
            "workspace launch agent-1 development native x746f6f6c2d686f7374 x6120620acebb x\n\
             worktree src/my project\ncheckout src/checkout\nrepository .local/share/td-agent/ws/w/r.git\n\
             read .local/share/td-agent/store/s.git/objects\nread Documents\nwrite output\nend\n");
        p.development = false;
        assert!(request(&p, &["maintain".into()])?.contains(" isolated native "));
        p.runtime = Some("freedesktop-sdk-25-08".into());
        assert!(request(&p, &["tool-host".into()]).is_err());
        p.development = true;
        assert!(request(&p, &["tool-host".into()])?.contains(" development freedesktop-sdk-25-08 "));
        p.runtime = Some("bogus\nend".into());
        assert!(request(&p, &["tool-host".into()]).is_err());
        Ok(())
    }

    #[test]
    fn plans_refuse_sensitive_paths_overlap_and_protocol_injection() {
        for path in [
            "/home/test",
            "/home/tester/x",
            "/srv/x",
            "/home/test/.ssh",
            "/home/test/src/../.ssh",
            "/home/test/src\nend",
            "/home/test/.local/share/td-agent/store/s.git/objects",
        ] {
            let mut p = policy();
            p.worktrees = vec![path.into()];
            assert!(request(&p, &["tool-host".into()]).is_err(), "{path}");
        }
        for path in [
            "/home/test/src",
            "/home/test/src/my project",
            "/home/test/src/my project/child",
        ] {
            let mut p = policy();
            p.read.push(path.into());
            assert!(request(&p, &["tool-host".into()]).is_err(), "{path}");
        }
        let mut p = policy();
        p.read = (0..32).map(|n| format!("/home/test/d{n}").into()).collect();
        assert!(request(&p, &["tool-host".into()]).is_err());
        p.read.pop();
        assert!(request(&p, &["tool-host".into()]).is_ok());
        for args in [
            vec![],
            vec![String::new()],
            vec!["a\0b".into()],
            vec!["x".into(); 129],
            vec!["x".repeat(MAX_REQUEST)],
        ] {
            assert!(request(&policy(), &args).is_err());
        }
    }

    #[test]
    fn allocation_refusals_are_recoverable() -> io::Result<()> {
        let p = policy();
        let args = vec!["tool-host".into()];
        let encode = |a: &td_alloc::Alloc, args: &[String]| {
            launch_request(
                a,
                Slot::parse("agent-1")?,
                Path::new("/home/test"),
                &p,
                args,
            )
        };
        (|| -> io::Result<()> {
            assert_eq!(
                encode(&td_alloc::Alloc::new(0), &args)
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            let one = td_alloc::Alloc::new(1);
            assert_eq!(encode(&one, &args)?, "workspace launch agent-1 development native x746f6f6c2d686f7374\nworktree src/my project\nend\n");
            let length = encode(&UNLIMITED, &args)?.len();
            let mut args = args;
            args.push("a".repeat((MAX_REQUEST - length - 2) / 2));
            assert_eq!(encode(&td_alloc::Alloc::new(1), &args)?.len(), MAX_REQUEST);
            let error = launch_request(
                &td_alloc::Alloc::new(0),
                Slot::parse("agent-10")?,
                Path::new("/home/test"),
                &p,
                &args,
            )
            .err()
            .ok_or_else(|| io::Error::other("accepted oversized request"))?;
            assert!(error.to_string().contains("exceeds 64 KiB"));
            Ok(())
        })()?;
        Ok(())
    }

    #[test]
    fn socket_requests_preserve_refusals_and_first_host_byte() -> io::Result<()> {
        let dir = td_fs::TempDir::new("agent-intake")?;
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path)?;
        let root = Root {
            transport: crate::workspace_intake::Root {
                socket: &path,
                patience: Duration::ZERO,
            },
        };
        let server = std::thread::spawn(move || -> io::Result<()> {
            for (expected, answer) in [
                ("workspace create agent-1\n", &b"ok 98304\n"[..]),
                ("workspace create agent-1\n", b"refused exists\n"),
                ("workspace status agent-1\n", b"ok held 98304\n"),
                ("workspace delete agent-1\n", b"ok\n"),
                ("workspace launch agent-1 development native x746f6f6c2d686f7374\nworktree src/my project\nend\n", b"ok\n\x04\x00"),
            ] {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut got = vec![0; expected.len()];
                stream.read_exact(&mut got)?;
                assert_eq!(got, expected.as_bytes());
                stream.write_all(answer)?;
            }
            Ok(())
        });
        let slot = Slot::parse("agent-1")?;
        assert_eq!(
            root.launch(
                &td_alloc::Alloc::new(0),
                slot,
                Path::new("/home/test"),
                &policy(),
                &["tool-host".into()]
            )
            .err()
            .map(|e| e.kind()),
            Some(io::ErrorKind::OutOfMemory)
        );
        (|| -> io::Result<()> {
            assert_eq!(
                root.delete(&td_alloc::Alloc::new(0), slot, &mut Vec::new())
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::OutOfMemory)
            );
            let allowance = td_alloc::Alloc::new(1);
            let mut reply = Vec::new();
            assert_eq!(
                root.create(&allowance, slot, &mut reply)?,
                Created::Ready(98304)
            );
            assert_eq!(root.create(&allowance, slot, &mut reply)?, Created::Held);
            assert_eq!(
                root.status(&allowance, slot, &mut reply)??,
                Status::Held(98304)
            );
            root.delete(&allowance, slot, &mut reply)??;
            Ok(())
        })()?;
        let mut host = root.launch(
            &td_alloc::Alloc::new(1),
            slot,
            Path::new("/home/test"),
            &policy(),
            &["tool-host".into()],
        )?;
        let mut first = [0; 2];
        host.read_exact(&mut first)?;
        assert_eq!(first, [4, 0]);
        assert!(host.read_timeout()?.is_none());
        assert!(host.write_timeout()?.is_none());
        server
            .join()
            .map_err(|_| io::Error::other("server panicked"))??;
        Ok(())
    }
}
