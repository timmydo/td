//! Host commands run with a shared cancellation/deadline and bounded captured output.
use crate::R;
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use td_crypto::{Crypto, Digest, Provider};
use td_json::Json;

pub fn require(condition: bool, message: &str) -> R<()> {
    if condition {
        Ok(())
    } else {
        Err(owned(message)?.into())
    }
}
pub(crate) fn require_in(admission: &td_alloc::Alloc, condition: bool, message: &str) -> R<()> {
    if condition {
        Ok(())
    } else {
        Err(td_alloc::string_in(admission, message)?.into())
    }
}

pub(crate) fn allocation_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<td_alloc::Error>()
        || matches!(
            error.downcast_ref(),
            Some(td_alloc::BudgetError::Allocation | td_alloc::BudgetError::Limit)
        )
        || matches!(
            error.downcast_ref(),
            Some(td_alloc::FormatError::Allocation)
        )
}

pub(crate) fn command_error(
    error: crate::DeployError,
    message: &'static str,
) -> crate::DeployError {
    if allocation_error(&*error) {
        error
    } else {
        message.into()
    }
}

pub fn owned(s: &str) -> R<String> {
    Ok(td_alloc::string(s)?)
}
pub fn fmt(args: std::fmt::Arguments<'_>) -> R<String> {
    Ok(td_alloc::format(args)?)
}
pub fn child(parent: &Path, name: &str) -> R<PathBuf> {
    child_in(&td_alloc::ScopedReservations, parent, name)
}
pub(crate) fn child_in(
    admission: &impl td_alloc::Reservations,
    parent: &Path,
    name: &str,
) -> R<PathBuf> {
    child_with_suffix(admission, parent, name, "")
}
pub(crate) fn child_with_suffix(
    admission: &impl td_alloc::Reservations,
    parent: &Path,
    name: &str,
    suffix: &str,
) -> R<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let parent = if Path::new(name).is_absolute() {
        &[]
    } else {
        parent.as_os_str().as_bytes()
    };
    let separator = !parent.is_empty() && !parent.ends_with(b"/");
    let capacity = parent
        .len()
        .checked_add(usize::from(separator))
        .and_then(|len| len.checked_add(name.len()))
        .and_then(|len| len.checked_add(suffix.len()))
        .ok_or(td_alloc::Error)?;
    let mut bytes = td_alloc::with_capacity_in(admission, capacity)?;
    td_alloc::extend_from_slice_in(admission, &mut bytes, parent)?;
    if separator {
        td_alloc::push_in(admission, &mut bytes, b'/')?;
    }
    td_alloc::extend_from_slice_in(admission, &mut bytes, name.as_bytes())?;
    td_alloc::extend_from_slice_in(admission, &mut bytes, suffix.as_bytes())?;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}
/// A copy of `value` through its text, so growth stays fallible.
pub fn copy_json(value: &Json) -> R<Json> {
    Ok(td_json::parse(&fmt(format_args!("{value}"))?)?)
}
pub fn set(obj: &mut Json, key: &str, value: Json) -> R<()> {
    set_in(&td_alloc::ScopedReservations, obj, key, value)
}
pub fn set_in(
    admission: &impl td_alloc::Reservations,
    obj: &mut Json,
    key: &str,
    value: Json,
) -> R<()> {
    let Json::Obj(fields) = obj else {
        return Err("expected JSON object".into());
    };
    if let Some((_, slot)) = fields.iter_mut().find(|(k, _)| k == key) {
        *slot = value;
    } else {
        td_alloc::push_in(
            admission,
            fields,
            (td_alloc::string_in(admission, key)?, value),
        )?;
    }
    Ok(())
}
pub(crate) fn file_matches(mut file: File, wanted: &[u8], limit: usize) -> io::Result<bool> {
    let mut buf = [0; 1024];
    let mut read = 0usize;
    let mut same = true;
    loop {
        let remaining = limit.saturating_sub(read);
        let count = remaining.saturating_add(1).min(buf.len());
        let chunk = buf.get_mut(..count).ok_or(io::ErrorKind::InvalidData)?;
        let n = match file.read(chunk) {
            Ok(0) => return Ok(same && wanted.len() == read),
            Ok(n) if n <= remaining => n,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let end = read + n;
        same &= wanted.get(read..end) == chunk.get(..n);
        read = end;
    }
}

pub fn random_hex(n: usize) -> R<String> {
    let mut bytes = td_alloc::filled(n, 0u8)?;
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    hex(&bytes)
}
fn hex(bytes: &[u8]) -> R<String> {
    use std::fmt::Write as _;
    let mut output = String::new();
    td_alloc::reserve_string(
        &mut output,
        bytes.len().checked_mul(2).ok_or("hex capacity")?,
    )?;
    for b in bytes {
        write!(&mut output, "{b:02x}")?;
    }
    Ok(output)
}
pub fn digest(path: &Path) -> R<String> {
    digest_reader(&mut File::open(path)?)
}
/// SHA-256 of what `input` yields from its current position.
pub fn digest_reader(input: &mut impl Read) -> R<String> {
    hex(&digest_bytes(input)?)
}
pub fn digest_bytes(input: &mut impl Read) -> R<[u8; 32]> {
    let mut hash = Provider.sha256()?;
    let mut buffer = [0; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(buffer.get(..n).ok_or("digest length")?)?;
    }
    Ok(hash.finish()?)
}
pub fn private_dir(parent: &Path, prefix: &str) -> R<PathBuf> {
    let path = child(parent, &fmt(format_args!("{prefix}{}", random_hex(12)?))?)?;
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path)
}
pub(crate) fn staged_path(
    admission: &td_alloc::Alloc,
    directory: &Path,
    prefix: &str,
) -> R<PathBuf> {
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let mut storage = [0; 32];
    let suffix = td_alloc::format_into(
        &mut storage,
        format_args!("{:032x}", u128::from_be_bytes(nonce)),
    )?;
    child_with_suffix(admission, directory, prefix, suffix)
}

pub fn durable(admission: &td_alloc::Alloc, path: &Path, value: &impl std::fmt::Display) -> R<()> {
    write_durable(admission, path, |file| Ok(writeln!(file, "{value}")?))
}

pub(crate) fn write_durable(
    admission: &td_alloc::Alloc,
    path: &Path,
    write: impl FnOnce(&mut File) -> R<()>,
) -> R<()> {
    write_durable_state(admission, path, &mut false, write)
}

pub(crate) fn write_durable_state(
    admission: &td_alloc::Alloc,
    path: &Path,
    published: &mut bool,
    write: impl FnOnce(&mut File) -> R<()>,
) -> R<()> {
    *published = false;
    let parent = path.parent().ok_or("record parent")?;
    let tmp = staged_path(admission, parent, ".record-")?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> R<()> {
        write(&mut f)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        *published = true;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub fn free_bytes(path: &Path) -> R<u64> {
    let host = Host::default();
    let output = host.out(
        host.cmd("df")
            .args(["-B1", "--output=avail", "--"])
            .arg(path),
    )?;
    Ok(output
        .lines()
        .nth(1)
        .ok_or("filesystem space")?
        .trim()
        .parse()?)
}
/// The extracted Debian PostgreSQL production ran first and keeps for rollback.
pub const DEBIAN_POSTGRES: &str = "/opt/td-mta/postgresql";
pub const DEBIAN_TOOLS: &str = "/opt/td-mta/postgresql/usr/lib/postgresql/17/bin";
pub const DEBIAN_LIBRARIES: &str = "/opt/td-mta/postgresql/usr/lib/x86_64-linux-gnu";
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const DEBIAN_PATH: &str = "/opt/td-mta/postgresql/usr/lib/postgresql/17/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// `NAME-STEM-VERSION`, a store basename the recipe graph names: a
/// 32-character lowercase hash, the output stem and its version.
pub fn store_basename<'a>(name: &'a str, stem: &str) -> R<&'a str> {
    let version = name
        .split_at_checked(32)
        .filter(|(hash, _)| {
            hash.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        })
        .and_then(|(_, rest)| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_prefix(stem))
        .and_then(|rest| rest.strip_prefix('-'))
        .ok_or("unexpected store basename")?;
    (!version.is_empty()
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)))
    .then_some(version)
    .ok_or_else(|| "unexpected store basename".into())
}

/// N of a PostgreSQL `17.N` release.
pub fn postgres_minor(version: &str) -> R<u32> {
    let minor = version
        .strip_prefix("17.")
        .filter(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("expected a PostgreSQL 17.N release")?;
    Ok(minor.parse()?)
}

/// N of `postgres --version`'s `postgres (PostgreSQL) 17.N`.
pub fn banner_minor(banner: &str) -> R<u32> {
    let rest = banner
        .strip_prefix("postgres (PostgreSQL) ")
        .ok_or("unexpected PostgreSQL version")?;
    postgres_minor(rest.split_once(' ').map_or(rest, |(release, _)| release))
}

pub struct Host {
    pub admission: td_alloc::Alloc,
    until: Mutex<Option<Instant>>,
    recovering: AtomicBool,
    // The td-built tools' directory once selected; the Debian tree otherwise.
    tools: Mutex<Option<PathBuf>>,
}
impl Default for Host {
    fn default() -> Self {
        Self::new(td_alloc::Alloc::UNLIMITED)
    }
}
static CANCELLED: AtomicBool = AtomicBool::new(false);
static SUPERVISING: AtomicBool = AtomicBool::new(false);
pub fn block_signals() -> R<()> {
    crate::signal_sys::block()?;
    SUPERVISING.store(true, Ordering::SeqCst);
    Ok(())
}

fn command_label(cmd: &Command) -> &OsStr {
    let mut args = cmd.get_args();
    if cmd.get_program() == "env"
        && args.next() == Some(OsStr::new("--default-signal=INT,TERM"))
        && args.next() == Some(OsStr::new("--"))
    {
        return args.next().unwrap_or(cmd.get_program());
    }
    cmd.get_program()
}

fn check_status(
    admission: &td_alloc::Alloc,
    cmd: &Command,
    status: std::process::ExitStatus,
) -> R<()> {
    if status.success() {
        return Ok(());
    }
    Err(td_alloc::format_in(
        admission,
        format_args!("{} exited {status}", command_label(cmd).to_string_lossy()),
    )?
    .into())
}

impl Host {
    pub fn new(admission: td_alloc::Alloc) -> Self {
        Self {
            admission,
            until: Mutex::new(None),
            recovering: AtomicBool::new(false),
            tools: Mutex::new(None),
        }
    }
    pub fn cmd(&self, program: impl AsRef<OsStr>) -> Command {
        // Children must receive ordinary TERM/INT, including the WAL receiver.
        let mut cmd = Command::new("env");
        cmd.args(["--default-signal=INT,TERM", "--"])
            .arg(program)
            .env_clear()
            .env("HOME", "/root")
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("PGCONNECT_TIMEOUT", "3");
        // The extracted Debian tools need its library directory. td's find
        // their own through RUNPATH, which a library path would override.
        if self.debian_tools() {
            cmd.env("PATH", DEBIAN_PATH)
                .env("LD_LIBRARY_PATH", DEBIAN_LIBRARIES);
        } else {
            cmd.env("PATH", SYSTEM_PATH);
        }
        cmd
    }
    /// The selected PostgreSQL program `name`.
    pub fn tool(&self, name: &str) -> R<PathBuf> {
        let tools = self.tools.lock().unwrap_or_else(|e| e.into_inner());
        child_in(
            &self.admission,
            tools.as_deref().unwrap_or(Path::new(DEBIAN_TOOLS)),
            name,
        )
    }
    pub fn select_tools(&self, bin: Option<PathBuf>) {
        *self.tools.lock().unwrap_or_else(|e| e.into_inner()) = bin;
    }
    pub fn debian_tools(&self) -> bool {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }
    pub fn deadline(&self, until: Option<Instant>) {
        *self.until.lock().unwrap_or_else(|e| e.into_inner()) = until;
    }
    pub fn recover(&self) {
        self.recovering.store(true, Ordering::SeqCst);
        self.deadline(None);
    }
    pub fn remaining(&self) -> R<Duration> {
        if SUPERVISING.load(Ordering::SeqCst) && !self.recovering.load(Ordering::SeqCst) {
            if crate::signal_sys::requested()? {
                CANCELLED.store(true, Ordering::SeqCst);
            }
            if CANCELLED.load(Ordering::SeqCst) {
                return Err("deployment interrupted".into());
            }
        }
        match *self.until.lock().map_err(|_| "cutover clock")? {
            Some(end) => end
                .checked_duration_since(Instant::now())
                .ok_or_else(|| "listener interruption budget exhausted".into()),
            None => Ok(Duration::MAX),
        }
    }
    pub fn run(&self, cmd: &mut Command) -> R<()> {
        self.exec(cmd, &[], Duration::from_secs(40), true)?;
        Ok(())
    }
    pub fn out(&self, cmd: &mut Command) -> R<String> {
        let p = self.exec(cmd, &[], Duration::from_secs(40), true)?;
        Ok(td_alloc::string_in(
            &self.admission,
            std::str::from_utf8(&p.stdout)?.trim(),
        )?)
    }
    pub fn exec(
        &self,
        cmd: &mut Command,
        input: &[u8],
        timeout: Duration,
        check: bool,
    ) -> R<Output> {
        let (mut input_socket, child_in) = UnixStream::pair()?;
        let (mut output_socket, child_out) = UnixStream::pair()?;
        input_socket.set_nonblocking(true)?;
        output_socket.set_nonblocking(true)?;
        cmd.stdin(Stdio::from(OwnedFd::from(child_in)))
            .stdout(Stdio::from(OwnedFd::from(child_out)))
            .stderr(Stdio::null())
            .process_group(0);
        let end = Instant::now()
            .checked_add(timeout.min(self.remaining()?))
            .ok_or("command timeout")?;
        let mut child = cmd.spawn()?;
        // Release the parent's copies of the child ends, including on reusable Commands.
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
        let mut out = Vec::new();
        let mut pending = input;
        let mut writing = true;
        let mut eof = false;
        let mut buf = [0u8; 16384];
        let result = (|| -> R<_> {
            loop {
                self.remaining()?;
                if Instant::now() >= end {
                    return Err("command timed out".into());
                }
                if writing {
                    if pending.is_empty() {
                        input_socket.shutdown(Shutdown::Write)?;
                        writing = false;
                    } else {
                        match input_socket.write(pending) {
                            Ok(n) if n > 0 => pending = pending.get(n..).ok_or("write count")?,
                            Ok(_) => return Err("short command input".into()),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => writing = false,
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                if !eof {
                    match output_socket.read(&mut buf) {
                        Ok(0) => eof = true,
                        Ok(n) => {
                            if out.len().saturating_add(n) > 16 * 1024 * 1024 {
                                return Err("command output too large".into());
                            }
                            td_alloc::extend_from_slice_in(
                                &self.admission,
                                &mut out,
                                buf.get(..n).ok_or("read count")?,
                            )?;
                            continue;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                        Err(e) => return Err(e.into()),
                    }
                }
                // Keep the leader unreaped while descendants still hold stdout.
                // Its PID then remains reserved if we need to stop the group.
                if eof {
                    if let Some(done) = child.try_wait()? {
                        return Ok(done);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })();
        let status = match result {
            Ok(s) => s,
            Err(e) => {
                stop_group(&mut child);
                return Err(e);
            }
        };
        if check {
            check_status(&self.admission, cmd, status)?;
        }
        if check && !pending.is_empty() {
            return Err("command closed its input early".into());
        }
        Ok(Output {
            status,
            stdout: out,
            stderr: Vec::new(),
        })
    }
    pub fn run_to(
        &self,
        cmd: &mut Command,
        timeout: Duration,
        stdout_file: &File,
        stderr_file: Option<&File>,
    ) -> R<()> {
        let end = Instant::now()
            .checked_add(timeout.min(self.remaining()?))
            .ok_or("command timeout")?;
        cmd.stdin(Stdio::null())
            .stdout(stdout_file.try_clone()?)
            .stderr(match stderr_file {
                Some(f) => Stdio::from(f.try_clone()?),
                None => Stdio::null(),
            })
            .process_group(0);
        let mut process = cmd.spawn()?;
        loop {
            if let Some(s) = process.try_wait()? {
                return check_status(&self.admission, cmd, s);
            }
            if self.remaining().is_err() || Instant::now() >= end {
                stop_group(&mut process);
                return Err("command interrupted or timed out".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
pub(crate) fn stop_group(process: &mut Child) {
    let mut storage = [0; 11];
    if let Ok(group) = td_alloc::format_into(&mut storage, format_args!("-{}", process.id())) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", group])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = process.kill();
    let _ = process.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_matching_checks_late_chunks_and_the_exact_limit() -> R<()> {
        let tmp = td_fs::TempDir::new("mta-verdict")?;
        let path = tmp.path().join("record");
        let bytes = [b'x'; 2037];
        fs::write(&path, bytes)?;
        let matches = |wanted: &[u8], limit| file_matches(File::open(&path)?, wanted, limit);
        assert!(matches(&bytes, bytes.len())?);
        assert!(!matches(&bytes[..1700], bytes.len())?);
        let mut different = bytes;
        different[1900] = b'y';
        assert!(!matches(&different, bytes.len())?);
        assert!(
            matches(&bytes, bytes.len() - 1).is_err_and(|e| e.kind() == io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn failed_command_names_only_the_program() {
        let host = Host::default();
        let mut command = host.cmd("psql");
        command.args(["-c", "SELECT private_fixture"]);
        assert_eq!(command_label(&command), "psql");
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(1 << 8);
        assert!(
            matches!(check_status(&host.admission, &command, status), Err(e) if e.to_string() == "psql exited exit status: 1")
        );
    }

    #[test]
    fn commands_exchange_large_input_without_deadlock() -> R<()> {
        let input = vec![0x6a; 1024 * 1024];
        let host = Host::default();
        let result = host.exec(
            &mut Command::new("cat"),
            &input,
            Duration::from_secs(5),
            true,
        )?;
        assert_eq!(result.stdout, input);
        assert!(host
            .exec(
                &mut Command::new("true"),
                &input,
                Duration::from_secs(5),
                true
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn host_output_and_record_fields_obey_the_host_allowance() -> R<()> {
        td_alloc::with_reservation_limit(0, || -> R<()> {
            let host = Host::new(td_alloc::Alloc::new(0));
            let tmp = td_fs::TempDir::new("mail-command-admission")?;
            let pid_file = tmp.path().join("pid");
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo $$ > \"$1\"; echo ready; exec sleep 60", "test"])
                .arg(&pid_file);
            let result = host.exec(&mut cmd, &[], Duration::from_secs(5), true);
            assert!(matches!(result, Err(err) if err.is::<td_alloc::Error>()));
            let pid: u32 = fs::read_to_string(pid_file)?.trim().parse()?;
            assert!(!Path::new("/proc").join(pid.to_string()).exists());
            let mut record = Json::Obj(vec![("old".into(), Json::Null)]);
            set_in(&host.admission, &mut record, "old", Json::Bool(true))?;
            assert!(set_in(&host.admission, &mut record, "new", Json::Bool(false)).is_err());
            assert_eq!(record.get("old"), Some(&Json::Bool(true)));
            assert!(record.get("new").is_none());
            let host = Host::default();
            assert_eq!(host.out(Command::new("printf").arg("ready"))?, "ready");
            Ok(())
        })
    }

    #[test]
    fn deadline_reaps_group_when_a_descendant_holds_stdout() {
        let host = Host::default();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 60 & exit 0"]);
        let start = Instant::now();
        let result = host.exec(&mut cmd, &[], Duration::from_millis(150), true);
        assert!(matches!(result,Err(e) if e.to_string().contains("timed out")));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
