//! Named sandboxes used by another human-owned frontend. The profile reader,
//! root intake and relay are shared with the command-line frontend.
use crate::{intake, refused, state, wire, workload_accounts};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The sandbox's configuration at the start of a turn. Root reads its grants
/// and network again at every launch; no caller supplies replacement grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sandbox {
    pub name: String,
    pub runtime: Option<String>,
    pub home: PathBuf,
    pub personal_home_path: bool,
    pub profiles: PathBuf,
    pub mount_layout: crate::sandbox_layout::Layout,
    pub host_network: bool,
    pub shares: Vec<(PathBuf, bool)>,
}

pub fn valid_name(name: &str) -> bool {
    state::name(name).is_ok()
}

impl Sandbox {
    /// Read an existing profile and ask root for its account and grants.
    /// This creates no profile, account, directory or grant.
    pub fn load(
        admission: &impl td_alloc::Reservations,
        human: &Path,
        name: &str,
    ) -> io::Result<Self> {
        Self::load_from(admission, human, name, &intake::Root::new())
    }

    fn load_from(
        admission: &impl td_alloc::Reservations,
        human: &Path,
        name: &str,
        root: &intake::Root<'_>,
    ) -> io::Result<Self> {
        let human = std::fs::canonicalize(human)?;
        let profiles = state::child_path(admission, &human, ".local/share/td-sandbox/.profiles")?;
        let profile = state::Profile::load(admission, &profiles, name, None)?;
        let (_guard, layout) = profile.layout(admission)?;
        let mut reply = Vec::new();
        let request = intake::simple_in(admission, "grants", name)?;
        let rows = match root.ask_into(admission, &request, &mut reply)? {
            intake::Answer::Ok(rest) => intake::grant_rows(rest)?,
            intake::Answer::Refused(reason) => {
                return Err(td_alloc::string_in(admission, intake::shown(reason))
                    .map_or_else(|_| io::ErrorKind::Other.into(), io::Error::other));
            }
        };
        if !workload_accounts::WORKLOAD_UIDS.contains(&rows.uid) {
            return Err(io::Error::other("sandbox has no workload account"));
        }
        let home = if profile.personal_home_path {
            PathBuf::from(td_alloc::string_in(admission, state::text(&human)?).map_err(refused)?)
        } else {
            workload_accounts::Kind::Sandbox
                .format_home(rows.uid, |args| td_alloc::format_in(admission, args))
                .map(PathBuf::from)
                .map_err(refused)?
        };
        let shares = rows.directories(admission, |path| {
            if path.is_empty()
                || Path::new(path)
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(io::Error::other("sandbox grant is not home-relative"));
            }
            let (target, original) = layout.targets_in(admission, path, &home, &human)?;
            Ok(original.unwrap_or(target))
        })?;
        Ok(Self {
            name: td_alloc::string_in(admission, name).map_err(refused)?,
            runtime: profile.runtime,
            home,
            profiles,
            mount_layout: layout,
            personal_home_path: profile.personal_home_path,
            host_network: rows.host,
            shares,
        })
    }

    /// Run a command through the existing sandbox relay in pipes mode.
    /// Multiple agent tool instances may share the account; each has its own
    /// jail and channel. Dropping/shutting the channel ends that instance.
    /// Profile revalidation, request encoding and startup diagnostics share `admission`.
    /// The same allowance prepares reusable stdout and stderr storage before dispatch.
    pub fn launch(
        &self,
        admission: &impl td_alloc::Reservations,
        command: &[String],
    ) -> io::Result<(Output, Input, UnixStream)> {
        state::name(&self.name)?;
        if let Some(runtime) = &self.runtime {
            state::runtime(admission, runtime)?;
        }
        let line = intake::run(
            admission,
            &self.name,
            self.runtime.as_deref(),
            false,
            "dumb",
            command,
            self.personal_home_path,
        )?;
        let profile = state::Profile::load(
            admission,
            &self.profiles,
            &self.name,
            Some(state::Access::Session),
        )?;
        let (guard, layout) = profile.layout(admission)?;
        if profile.personal_home_path != self.personal_home_path
            || profile.runtime != self.runtime
            || layout != self.mount_layout
        {
            return Err(io::Error::other(
                "sandbox profile changed; prepare the sandbox again",
            ));
        }
        let buffers = RelayBuffers::new(admission)?;
        let mut channel = intake::Root::new().launch(
            admission,
            &intake::launch_request(admission, line, &layout, profile.kvm(admission)?)?,
        )?;
        channel.set_read_timeout(Some(crate::workspace_intake::LAUNCH_PATIENCE))?;
        wire::startup(&mut channel).map_err(|e| {
            td_alloc::format_in(
                admission,
                format_args!("sandbox relay failed to start: {e}; see {}", intake::LOG),
            )
            .map_or_else(|_| e, io::Error::other)
        })?;
        channel.set_read_timeout(None)?;
        drop(guard);
        drop(profile);
        channel.set_write_timeout(Some(Duration::from_millis(250)))?;
        let input = Input(channel.try_clone()?);
        let output = Output::new(channel.try_clone()?, buffers);
        Ok((output, input, channel))
    }
}

/// Raw command input framed for td-sandbox. A partial frame failure is fatal:
/// a caller must never retry its payload as a second relay frame.
pub struct Input(UnixStream);
impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let bytes = bytes
            .get(..bytes.len().min(wire::LIMIT))
            .unwrap_or_default();
        if bytes.is_empty() {
            return Ok(0);
        }
        wire::send(&mut self.0, wire::INPUT, bytes).map_err(|_| {
            let _ = self.0.shutdown(std::net::Shutdown::Both);
            io::Error::from(io::ErrorKind::BrokenPipe)
        })?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

const STDERR_LIMIT: usize = 4096;
static NO_GROWTH: td_alloc::Alloc = td_alloc::Alloc::new(0);

struct RelayBuffers {
    frame: Vec<u8>,
    stderr: Vec<u8>,
}

impl RelayBuffers {
    fn new(admission: &impl td_alloc::Reservations) -> io::Result<Self> {
        let frame = td_alloc::filled_vec(admission, wire::LIMIT, 0).map_err(refused)?;
        let mut stderr = Vec::new();
        td_alloc::reserve_vec_exact(admission, &mut stderr, STDERR_LIMIT).map_err(refused)?;
        Ok(Self { frame, stderr })
    }
}

#[derive(Debug)]
enum RelayFailure {
    Read(io::Error, Vec<u8>),
    Exit(u8, Vec<u8>),
}

impl std::fmt::Display for RelayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stderr = |bytes| std::str::from_utf8(bytes).unwrap_or("non-UTF-8 stderr");
        match self {
            Self::Read(error, tail) => write!(
                f,
                "sandbox relay ended: {error}; {}; see {}",
                stderr(tail),
                intake::LOG
            ),
            Self::Exit(code, tail) => {
                write!(f, "sandbox command exited Some({code}): {}", stderr(tail))
            }
        }
    }
}
impl std::error::Error for RelayFailure {}

/// Only stdout reaches the tool protocol. Errors carry the retained stderr tail.
pub struct Output {
    channel: UnixStream,
    buffers: RelayBuffers,
    pending: std::ops::Range<usize>,
    end: Option<Result<(), io::ErrorKind>>,
}

impl Output {
    fn new(channel: UnixStream, buffers: RelayBuffers) -> Self {
        Self {
            channel,
            buffers,
            pending: 0..0,
            end: None,
        }
    }

    fn failed(&mut self, error: io::Error) -> io::Error {
        let kind = error.kind();
        self.end = Some(Err(kind));
        io::Error::new(
            kind,
            RelayFailure::Read(error, std::mem::take(&mut self.buffers.stderr)),
        )
    }
}

impl Read for Output {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.pending.is_empty() {
                let mut pending = self
                    .buffers
                    .frame
                    .get(self.pending.start..self.pending.end)
                    .ok_or(io::ErrorKind::InvalidData)?;
                let n = pending.read(bytes)?;
                self.pending.start += n;
                return Ok(n);
            }
            if let Some(end) = self.end {
                return end.map(|()| 0).map_err(io::Error::from);
            }
            match wire::read_into(&mut self.channel, &mut self.buffers.frame) {
                Ok((wire::OUTPUT, payload)) => self.pending = 0..payload.len(),
                Ok((wire::ERROR, payload)) => {
                    let kept = payload
                        .get(payload.len().saturating_sub(STDERR_LIMIT)..)
                        .unwrap_or_default();
                    let tail = &mut self.buffers.stderr;
                    let discard = (tail.len() + kept.len()).saturating_sub(STDERR_LIMIT);
                    tail.drain(..discard);
                    td_alloc::extend_from_slice_in(&NO_GROWTH, tail, kept).map_err(refused)?;
                }
                Ok((wire::EXIT, [code])) => {
                    if *code != 0 {
                        self.end = Some(Err(io::ErrorKind::Other));
                        return Err(io::Error::other(RelayFailure::Exit(
                            *code,
                            std::mem::take(&mut self.buffers.stderr),
                        )));
                    }
                    self.end = Some(Ok(()));
                }
                Ok(_) => {
                    return Err(self.failed(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid sandbox output frame",
                    )))
                }
                Err(e) => return Err(self.failed(e)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    #[test]
    fn relay_preserves_binary_streams_and_keeps_stderr_out() -> io::Result<()> {
        let (ours, mut theirs) = UnixStream::pair()?;
        let mut output = Output::new(ours.try_clone()?, RelayBuffers::new(&UNLIMITED)?);
        let mut input = Input(ours);
        input.write_all(b"\0hello\n")?;
        assert_eq!(
            wire::read(&UNLIMITED, &mut theirs)?,
            (wire::INPUT, b"\0hello\n".to_vec())
        );
        wire::send(&mut theirs, wire::OUTPUT, b"")?;
        wire::send(&mut theirs, wire::ERROR, b"diagnostic")?;
        wire::send(&mut theirs, wire::OUTPUT, b"\0reply")?;
        wire::send(&mut theirs, wire::OUTPUT, b"next")?;
        wire::send(&mut theirs, wire::EXIT, &[0])?;
        td_alloc::with_reservation_limit(0, || -> io::Result<()> {
            let mut bytes = [0; 3];
            for expected in [&b"\0re"[..], b"ply", b"nex", b"t"] {
                let count = output.read(&mut bytes)?;
                assert_eq!(bytes.get(..count), Some(expected));
            }
            assert_eq!(output.read(&mut bytes)?, 0);
            assert_eq!(output.read(&mut bytes)?, 0);
            Ok(())
        })?;
        assert_eq!(output.buffers.stderr, b"diagnostic");
        Ok(())
    }
    #[test]
    fn relay_errors_and_unreported_end_never_become_clean_eof() -> io::Result<()> {
        for frame in [
            (wire::EXIT, vec![7]),
            (wire::EXIT, vec![]),
            (wire::INPUT, vec![1]),
        ] {
            let (ours, mut theirs) = UnixStream::pair()?;
            wire::send(&mut theirs, wire::ERROR, &vec![b'x'; wire::LIMIT])?;
            wire::send(&mut theirs, frame.0, &frame.1)?;
            drop(theirs);
            let mut output = Output::new(ours, RelayBuffers::new(&UNLIMITED)?);
            let error = td_alloc::with_reservation_limit(0, || output.read_to_end(&mut Vec::new()))
                .err()
                .ok_or_else(|| io::Error::other("invalid frame or failed exit was accepted"))?;
            assert!(error.to_string().contains(&"x".repeat(STDERR_LIMIT)));
            assert!(output.read(&mut [0]).is_err());
        }
        let (ours, theirs) = UnixStream::pair()?;
        drop(theirs);
        let mut input = Input(ours.try_clone()?);
        assert_eq!(
            input.write(b"call").err().map(|e| e.kind()),
            Some(io::ErrorKind::BrokenPipe)
        );
        let mut output = Output::new(ours, RelayBuffers::new(&UNLIMITED)?);
        assert!(output.read(&mut [0]).is_err());
        Ok(())
    }

    #[test]
    fn failed_relay_keeps_the_last_stderr_bytes_across_frames() -> io::Result<()> {
        let (ours, mut theirs) = UnixStream::pair()?;
        let mut output = Output::new(ours, RelayBuffers::new(&UNLIMITED)?);
        wire::send(&mut theirs, wire::ERROR, &[b'a'; wire::LIMIT])?;
        wire::send(&mut theirs, wire::ERROR, b"end")?;
        // A partial stdout payload is never published.
        theirs.write_all(&[wire::OUTPUT, 2, 0, 0, 0, 99])?;
        drop(theirs);
        let mut byte = [0; 1];
        let err = td_alloc::with_reservation_limit(0, || output.read(&mut byte))
            .err()
            .ok_or_else(|| io::Error::other("accepted partial stdout"))?;
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let text = err.to_string();
        assert!(text.contains(&format!("; {}end; see ", "a".repeat(STDERR_LIMIT - 3))));
        assert_eq!(byte, [0]);
        assert!(output.read(&mut byte).is_err());
        Ok(())
    }

    #[test]
    fn relay_preparation_admits_both_buffers_before_io() -> io::Result<()> {
        td_alloc::with_reservation_limit(0, || -> io::Result<()> {
            for attempts in 0..2 {
                assert_eq!(
                    RelayBuffers::new(&td_alloc::Alloc::new(attempts))
                        .err()
                        .map(|e| e.kind()),
                    Some(io::ErrorKind::OutOfMemory)
                );
            }
            let buffers = RelayBuffers::new(&td_alloc::Alloc::new(2))?;
            assert_eq!(buffers.frame.len(), wire::LIMIT);
            assert!(buffers.stderr.capacity() >= STDERR_LIMIT);
            Ok(())
        })
    }

    #[test]
    fn a_missing_profile_is_not_created() -> io::Result<()> {
        let home = td_fs::TempDir::new("sandbox-client-missing")?;
        assert!(Sandbox::load(&UNLIMITED, &home, "absent").is_err());
        assert!(!home.join(".local").exists());
        assert!(Sandbox::load(&UNLIMITED, &home, "../outside").is_err());
        Ok(())
    }

    fn discover(
        human: &Path,
        admission: &impl td_alloc::Reservations,
        reply: &[u8],
    ) -> io::Result<Sandbox> {
        use std::io::BufRead;
        let dir = td_fs::TempDir::new("sandbox-discovery-intake")?;
        let socket = dir.join("intake");
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let root = intake::Root {
            socket: &socket,
            patience: Duration::ZERO,
        };
        std::thread::scope(|scope| {
            let server = scope.spawn(|| -> io::Result<()> {
                let (mut stream, _) = listener.accept()?;
                let mut request = String::new();
                if io::BufReader::new(&stream).read_line(&mut request)? != 0 {
                    assert_eq!(request, "grants dev\n");
                    stream.write_all(reply)?;
                }
                Ok(())
            });
            let result = td_alloc::with_reservation_limit(0, || {
                Sandbox::load_from(admission, human, "dev", &root)
            });
            // A profile reservation can fail before discovery connects.
            drop(UnixStream::connect(&socket)?);
            server
                .join()
                .map_err(|_| io::Error::other("grant server panicked"))??;
            result
        })
    }

    #[test]
    fn discovery_uses_the_callers_allowance_and_publishes_only_a_complete_snapshot(
    ) -> io::Result<()> {
        let human = td_fs::TempDir::new("sandbox-discovery")?;
        let profiles = state::profiles(&state::base(&human)?)?;
        drop(state::Profile::create(
            &profiles,
            "dev",
            Some("native-glibc".into()),
            None,
        )?);
        std::fs::write(
            profiles.join("dev/mounts"),
            b"project\tbuild\nbooks\t/data\n",
        )?;
        let answer = b"ok 98304 host 3\nrw\tproject\nro\tbooks\nro\tMy Pictures\n";
        let mut attempts = 0;
        let snapshot = loop {
            match discover(&human, &td_alloc::Alloc::new(attempts), answer) {
                Ok(snapshot) => break snapshot,
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::OutOfMemory),
            }
            attempts += 1;
            assert!(attempts < 128, "discovery never completed");
        };
        assert!(attempts > 0);
        assert!(snapshot.host_network);
        assert_eq!(snapshot.name, "dev");
        assert_eq!(snapshot.runtime.as_deref(), Some("native-glibc"));
        assert_eq!(snapshot.home, Path::new("/var/lib/td/workloads/98304"));
        assert_eq!(
            snapshot.shares,
            [
                (snapshot.home.join("build"), true),
                (PathBuf::from("/data"), false),
                (std::fs::canonicalize(&*human)?.join("My Pictures"), false)
            ]
        );
        // A refusal or a bad final row cannot yield a partial share list.
        let refusal = discover(&human, &UNLIMITED, b"refused final: unavailable\n")
            .err()
            .ok_or_else(|| io::Error::other("accepted a refused query"))?;
        assert_eq!(refusal.to_string(), "unavailable");
        // Find the first budget that reaches the refusal. Its last attempt
        // paid for reply storage, leaving none to copy the diagnostic.
        let mut fallback = None;
        for limit in 0..=attempts {
            let error = discover(
                &human,
                &td_alloc::Alloc::new(limit),
                b"refused final: unavailable\n",
            )
            .err()
            .ok_or_else(|| io::Error::other("accepted a refused query"))?;
            if error.kind() != io::ErrorKind::OutOfMemory {
                fallback = Some(error);
                break;
            }
        }
        let fallback = fallback.ok_or_else(|| io::Error::other("missing refusal"))?;
        assert_eq!(fallback.kind(), io::ErrorKind::Other);
        assert!(fallback.get_ref().is_none());
        assert!(discover(
            &human,
            &UNLIMITED,
            b"ok 98304 off 2\nro\tbooks\nrw\t../outside\n"
        )
        .is_err());
        assert!(discover(&human, &UNLIMITED, b"ok 0 off 0\n").is_err());
        let mut profile = state::Profile::open(&profiles, "dev", state::Access::Change)?;
        profile.personal_home_path = true;
        profile.save()?;
        drop(profile);
        let snapshot = discover(&human, &UNLIMITED, b"ok 98304 off 1\nro\tproject\n")?;
        assert!(snapshot.personal_home_path && !snapshot.host_network);
        assert_eq!(snapshot.home, std::fs::canonicalize(&*human)?);
        assert_eq!(snapshot.shares, [(snapshot.home.join("build"), false)]);
        Ok(())
    }
}
