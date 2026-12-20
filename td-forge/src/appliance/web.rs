//! The image supplies the identities, paths and network bindings for the review origin.
use super::{forge, invalid, BIN, INTERVAL, REPO};
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod acme;

const REVIEW_RUN: &str = "/run/td-review-web";

/// Where one review origin keeps its inputs and service state.
struct Layout<'a> {
    /// The root-provisioned enrollment: whether this disk serves review
    /// and the origin it was built with.
    enrollment: &'a Path,
    /// The operator's current origin, replacing the enrollment's line.
    state: &'a Path,
    approval: &'a Path,
    listen: &'a Path,
    /// The gateway's private home, the parent of its checkpoint.
    gateway: &'a Path,
    passkeys: &'a Path,
    /// The handler waits for the repository.
    repo: &'a Path,
    /// The owner of the operator's state directory.
    operator: u32,
    /// The owner of the provisioned files.
    provisioner: u32,
    /// The deployment's static gateway, which owns ACME syntax.
    check: Option<&'a Path>,
    /// How often a launcher rereads the origin.
    interval: Duration,
}

fn appliance() -> Layout<'static> {
    Layout {
        enrollment: Path::new("/var/lib/td/forge-review"),
        state: Path::new("/var/lib/td/forge-acme/review"),
        approval: Path::new("/var/lib/td/forge-acme/approved"),
        listen: Path::new("/var/lib/td/forge-listen"),
        gateway: Path::new("/var/home/td-review-https"),
        passkeys: Path::new("/var/home/td-git/review-passkeys"),
        repo: Path::new(REPO),
        operator: 980,
        provisioner: 0,
        check: Some(Path::new("/bin/td-https")),
        interval: INTERVAL,
    }
}

const CHECKPOINT: &str = "account";
/// The settings and generation the gateway's checkpoint was started for.
const RECORD: &str = "origin";
/// The host the handler's passkeys are bound to.
const PASSKEY_HOST: &str = "host";
/// The origin generation the handler's passkeys were last started for.
const PASSKEY_GENERATION: &str = "generation";

/// `dir/name` in `buf`, without allocating.
fn child<'b>(dir: &Path, name: &str, buf: &'b mut [u8; 256]) -> io::Result<&'b Path> {
    let dir = dir.as_os_str().as_bytes();
    let len = dir.len() + 1 + name.len();
    let out = buf.get_mut(..len).ok_or_else(invalid)?;
    let (head, tail) = out.split_at_mut(dir.len());
    head.copy_from_slice(dir);
    let (slash, rest) = tail.split_first_mut().ok_or_else(invalid)?;
    *slash = b'/';
    rest.copy_from_slice(name.as_bytes());
    Ok(Path::new(OsStr::from_bytes(out)))
}

#[derive(Clone, Copy, PartialEq)]
struct Origin<'a> {
    host: &'a str,
    email: &'a str,
    directory: &'a str,
    deferred: bool,
    /// Zero for the enrollment. Every rename takes a larger one, so a
    /// rename and its reversal are still a change.
    generation: u64,
}

/// Both sources of the origin. The enrollment alone decides whether there is one.
struct Origins<'a> {
    enrollment: Option<Origin<'a>>,
    state: Option<Origin<'a>>,
}

impl Origins<'_> {
    fn current(&self) -> Option<&Origin<'_>> {
        self.enrollment
            .as_ref()
            .map(|e| self.state.as_ref().unwrap_or(e))
    }
}

fn parse(text: &str) -> io::Result<Origin<'_>> {
    let mut fields = text.strip_suffix('\n').ok_or_else(invalid)?.split(' ');
    let (
        Some(host),
        Some(email),
        Some(directory),
        Some(mode @ ("--accept-terms" | "--defer-acme")),
        None,
    ) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    )
    else {
        return Err(invalid());
    };
    if [host, email, directory]
        .iter()
        .any(|field| field.is_empty() || !field.bytes().all(|b| b.is_ascii_graphic()))
        || host.starts_with('-')
        || !directory.starts_with("https://")
    {
        return Err(invalid());
    }
    Ok(Origin {
        host,
        email,
        directory,
        deferred: mode == "--defer-acme",
        generation: 0,
    })
}

fn parse_generation(text: &str) -> Option<u64> {
    text.strip_suffix('\n')
        .filter(|n| !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse().ok())
}

/// The origin line, then `generation N`.
fn parse_state(text: &str) -> io::Result<Origin<'_>> {
    let end = text.find('\n').ok_or_else(invalid)? + 1;
    let (line, rest) = (text.get(..end), text.get(end..));
    let mut origin = parse(line.ok_or_else(invalid)?)?;
    origin.generation = rest
        .and_then(|r| r.strip_prefix("generation "))
        .and_then(parse_generation)
        .ok_or_else(invalid)?;
    Ok(origin)
}

fn read_into(file: File, buf: &mut [u8; 2049]) -> io::Result<&str> {
    let n = io::copy(&mut file.take(buf.len() as u64), &mut &mut buf[..])? as usize;
    let bytes = buf.get(..n).filter(|_| n < buf.len()).ok_or_else(invalid)?;
    std::str::from_utf8(bytes).map_err(|_| invalid())
}

fn load<'a>(path: &Path, buf: &'a mut [u8; 2049]) -> io::Result<Option<Origin<'a>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    parse(read_into(file, buf)?).map(Some)
}

/// The operator's directory holds the approval and the current origin.
fn operator_dir<'a>(layout: &Layout<'a>) -> io::Result<&'a Path> {
    let path = layout.approval.parent().ok_or_else(invalid)?;
    let dir = fs::symlink_metadata(path)?;
    if !dir.is_dir() || dir.uid() != layout.operator || dir.mode() & 0o7777 != 0o711 {
        return Err(invalid());
    }
    Ok(path)
}

/// The operator chooses the name alone: the contact and issuer stay the
/// enrollment's, and the origin stays deferred.
fn load_state<'a>(
    layout: &Layout<'_>,
    enrollment: &Origin<'_>,
    buf: &'a mut [u8; 2049],
) -> io::Result<Option<Origin<'a>>> {
    match fs::symlink_metadata(layout.state) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    operator_dir(layout)?;
    let (file, meta) = td_fs::open_real_file(layout.state, "review origin")?;
    if meta.uid() != layout.operator || meta.nlink() != 1 || meta.mode() & 0o7777 != 0o644 {
        return Err(invalid());
    }
    let origin = parse_state(read_into(file, buf)?)?;
    if !origin.deferred
        || origin.email != enrollment.email
        || origin.directory != enrollment.directory
    {
        return Err(invalid());
    }
    Ok(Some(origin))
}

fn origins<'a>(
    layout: &Layout<'_>,
    enrolled: &'a mut [u8; 2049],
    current: &'a mut [u8; 2049],
) -> io::Result<Origins<'a>> {
    let enrollment = load(layout.enrollment, enrolled)?;
    if enrollment.is_none() && layout.listen.try_exists()? {
        return Err(invalid());
    }
    let state = match &enrollment {
        Some(enrolled) => load_state(layout, enrolled, current)?,
        None => None,
    };
    let origins = Origins { enrollment, state };
    if origins.current().is_some_and(|o| o.deferred) {
        operator_dir(layout)?;
    }
    Ok(origins)
}

// td-svc has already checked the common ancestors through the review
// condition. No origin parsing or network reads before td-login.
fn trusted_file(layout: &Layout<'_>, path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.uid() != layout.provisioner || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn direct(layout: &Layout<'_>) -> io::Result<bool> {
    match trusted_file(layout, layout.listen) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    }
    let mut buf = [0; 8];
    let n = io::copy(&mut File::open(layout.listen)?.take(8), &mut &mut buf[..])?;
    if buf.get(..n as usize) != Some(b"direct\n".as_slice()) {
        return Err(invalid());
    }
    trusted_file(layout, layout.enrollment)?;
    Ok(true)
}

fn drop_to_gateway() -> Command {
    let mut cmd = Command::new("/bin/td-login");
    cmd.env_clear().args([
        "exec-service-as",
        "td-review-https",
        "--",
        BIN,
        "appliance",
        "review-https",
    ]);
    cmd
}

pub(super) fn start_review() -> io::Result<()> {
    let mut cmd = drop_to_gateway();
    if direct(&appliance())? {
        // Only this unit's exec chain inherits the listeners. Logs use stderr.
        cmd.stdin(OwnedFd::from(TcpListener::bind("0.0.0.0:80")?))
            .stdout(OwnedFd::from(TcpListener::bind("0.0.0.0:443")?));
    }
    Err(cmd.exec())
}

fn command(role: &str, origin: &Origin<'_>, inherited: bool) -> io::Result<Command> {
    let cmd = match role {
        "review-https" => {
            let mut cmd = Command::new("/bin/td-https");
            cmd.args([
                origin.host,
                origin.email,
                origin.directory,
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
            ]);
            if inherited {
                cmd.arg("--inherited");
            } else {
                cmd.args(["0.0.0.0:8081", "0.0.0.0:8444"]);
            }
            cmd.args([
                "--accept-terms",
                "--session-cookie",
                crate::scgi::REVIEW_COOKIE,
            ]);
            cmd
        }
        "review-scgi" => {
            let mut cmd = forge(role);
            cmd.args([
                origin.host,
                "operator",
                REVIEW_RUN,
                "--passkeys",
                "/var/home/td-git/review-passkeys",
                "--appliance-keys",
            ]);
            cmd
        }
        _ => return Err(invalid()),
    };
    Ok(cmd)
}

/// Whether the current origin is still `origin`, generation included. An
/// unreadable one has changed.
fn unchanged(layout: &Layout<'_>, origin: &Origin<'_>) -> bool {
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    origins(layout, &mut a, &mut b).is_ok_and(|o| o.current() == Some(origin))
}

/// Waits while `pending`. A changed origin ends the wait with false.
fn wait(
    layout: &Layout<'_>,
    origin: &Origin<'_>,
    mut pending: impl FnMut() -> io::Result<bool>,
) -> io::Result<bool> {
    while pending()? {
        std::thread::sleep(layout.interval);
        if !unchanged(layout, origin) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Runs the service and ends it once the operator renames the origin. A
/// clean exit lets td-svc start it again for the new name. SIGKILL ends
/// it: neither td-https nor the handler handles SIGTERM, whose default
/// action would end them the same way, and both keep their state crash
/// safe.
fn supervise(layout: &Layout<'_>, origin: &Origin<'_>, mut command: Command) -> io::Result<()> {
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            writeln!(io::stderr(), "td-forge: review service ended: {status}")?;
            return Err(invalid());
        }
        std::thread::sleep(layout.interval);
        if !unchanged(layout, origin) {
            child.kill()?;
            child.wait()?;
            writeln!(io::stderr(), "td-forge: review origin changed, restarting")?;
            return Ok(());
        }
    }
}

fn read_private<'a>(path: &Path, buf: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    let (mut file, meta) = match td_fs::open_real_file(path, "review record") {
        Ok(pair) => pair,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.uid() != fs::metadata("/proc/self")?.uid()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid());
    }
    let n = io::copy(&mut (&mut file).take(buf.len() as u64), &mut &mut buf[..])? as usize;
    buf.get(..n)
        .filter(|_| n < buf.len())
        .map(Some)
        .ok_or_else(invalid)
}

/// The settings line and generation an origin's state was started for.
fn record<'a>(origin: &Origin<'_>, buf: &'a mut [u8; 2200]) -> io::Result<&'a [u8]> {
    let mut lines = [0; 2100];
    let settings =
        std::str::from_utf8(acme::settings(origin, &mut lines)?).map_err(|_| invalid())?;
    let text = td_alloc::format_into(
        buf,
        format_args!("{settings}generation {}\n", origin.generation),
    )
    .map_err(|_| invalid())?;
    Ok(text.as_bytes())
}

/// A checkpoint is bound to one name, contact and issuer. Start a fresh one
/// when the origin or its generation is not the one the gateway last
/// started for. Without a record the checkpoint belongs to the enrollment.
fn reconcile_checkpoint(layout: &Layout<'_>, origins: &Origins<'_>) -> io::Result<()> {
    let (Some(current), Some(enrollment)) = (origins.current(), origins.enrollment.as_ref()) else {
        return Err(invalid());
    };
    let mut buf = [0; 2200];
    let wanted = record(current, &mut buf)?;
    let mut buf = [0; 2200];
    let enrolled = record(enrollment, &mut buf)?;
    let mut path_buf = [0; 256];
    let path = child(layout.gateway, RECORD, &mut path_buf)?;
    let mut buf = [0; 2200];
    let recorded = read_private(path, &mut buf)?;
    if recorded.unwrap_or(enrolled) != wanted {
        let mut checkpoint = [0; 256];
        match fs::remove_file(child(layout.gateway, CHECKPOINT, &mut checkpoint)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(()) => {
                File::open(layout.gateway)?.sync_all()?;
                writeln!(
                    io::stderr(),
                    "td-forge: starting a new certificate checkpoint for {}",
                    current.host
                )?;
            }
        }
    }
    if recorded != Some(wanted) {
        td_fs::replace(path, wanted, 0o600)?;
    }
    Ok(())
}

/// The handler records the host its passkeys are bound to and resets them
/// for another. A rename and its reversal keep the host, so the launcher
/// records the generation and, when it differs, empties the host record
/// first: the handler then resets as for a new host. A store from before
/// either record belongs to the enrollment.
fn reconcile_passkeys(layout: &Layout<'_>, origins: &Origins<'_>) -> io::Result<()> {
    let (Some(current), Some(enrollment)) = (origins.current(), origins.enrollment.as_ref()) else {
        return Err(invalid());
    };
    td_fs::private_dir(layout.passkeys)?;
    let (mut host_buf, mut generation_buf) = ([0; 256], [0; 256]);
    let host = child(layout.passkeys, PASSKEY_HOST, &mut host_buf)?;
    let generation = child(layout.passkeys, PASSKEY_GENERATION, &mut generation_buf)?;
    let mut buf = [0; 32];
    let recorded = match read_private(generation, &mut buf)? {
        Some(text) => std::str::from_utf8(text)
            .ok()
            .and_then(|t| t.strip_suffix('\n'))
            .and_then(|t| t.parse::<u64>().ok())
            .ok_or_else(invalid)?,
        None => {
            if read_private(host, &mut [0; 256])?.is_none() {
                td_fs::replace(host, enrollment.host.as_bytes(), 0o600)?;
            }
            0
        }
    };
    if recorded != current.generation {
        td_fs::replace(host, b"", 0o600)?;
    }
    let mut line = [0; 32];
    let text = td_alloc::format_into(&mut line, format_args!("{}\n", current.generation))
        .map_err(|_| invalid())?;
    if read_private(generation, &mut buf)? != Some(text.as_bytes()) {
        td_fs::replace(generation, text.as_bytes(), 0o600)?;
    }
    Ok(())
}

fn approved(layout: &Layout<'_>, origin: &Origin<'_>) -> io::Result<bool> {
    let mut lines = [0; 2100];
    let mut buf = [0; 64];
    let expected = acme::digest(acme::settings(origin, &mut lines)?, &mut buf)?;
    acme::approved(layout.approval, expected)
}

/// Everything a launcher does before its service starts. None when the
/// origin changed first: the launcher exits for td-svc to start it again.
fn prepare(layout: &Layout<'_>, role: &str, origins: &Origins<'_>) -> io::Result<Option<Command>> {
    let Some(review) = origins.current() else {
        return Ok(None);
    };
    if role == "review-https" {
        let command = command(role, review, direct(layout)?)?;
        reconcile_checkpoint(layout, origins)?;
        let ready = wait(layout, review, || {
            Ok(review.deferred && !approved(layout, review)?)
        })?;
        Ok(ready.then_some(command))
    } else {
        if !wait(layout, review, || Ok(!layout.repo.try_exists()?))? {
            return Ok(None);
        }
        reconcile_passkeys(layout, origins)?;
        command(role, review, false).map(Some)
    }
}

fn serve(layout: &Layout<'_>, role: &str) -> io::Result<()> {
    if !matches!(role, "review-https" | "review-scgi") {
        return Err(invalid());
    }
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    let origins = origins(layout, &mut a, &mut b)?;
    match (origins.current(), prepare(layout, role, &origins)?) {
        (Some(review), Some(command)) => supervise(layout, review, command),
        _ => Ok(()),
    }
}

pub(super) fn service(role: &str) -> io::Result<()> {
    serve(&appliance(), role)
}

/// The provisioning rule for a review name: a lowercase DNS name.
fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Larger than `old` and, from the clock, than any generation a lost or
/// damaged state may have held.
fn next_generation(old: u64) -> io::Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    old.checked_add(1)
        .map(|next| next.max(now))
        .ok_or_else(invalid)
}

/// Replaces the review host with HTTPS deferred. The approval goes first,
/// so a crash leaves either the old name deferred or the new one; the
/// services restart for the new name and reset what was bound to the old.
/// A stored origin that cannot be read is replaced.
fn rename(
    layout: &Layout<'_>,
    mut words: std::str::Split<'_, char>,
    out: &mut impl Write,
) -> io::Result<()> {
    let (Some(host), None) = (words.next(), words.next()) else {
        return Err(invalid());
    };
    if !valid_host(host) {
        return Err(invalid());
    }
    let mut a = [0; 2049];
    let enrollment = load(layout.enrollment, &mut a)?.ok_or_else(invalid)?;
    let dir = operator_dir(layout)?;
    let mut b = [0; 2049];
    // Unreadable is not absent: report it as `-` and replace it.
    let old = match load_state(layout, &enrollment, &mut b) {
        Ok(state) => Some(state.unwrap_or(enrollment)),
        Err(_) => None,
    };
    let renamed = Origin {
        host,
        deferred: true,
        generation: next_generation(old.as_ref().map_or(0, |o| o.generation))?,
        ..enrollment
    };
    if let Some(old) = old.as_ref().filter(|o| o.host == host) {
        acme::status(old, layout.approval, out)?;
        return writeln!(out, "unchanged {host}");
    }
    if let Some(gateway) = layout.check {
        let status = Command::new(gateway)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .args(["--check", host, renamed.email, renamed.directory])
            .status()?;
        if !status.success() {
            return Err(invalid());
        }
    }
    // Readers take at most 2048 bytes.
    let mut line = [0; 2048];
    let text = td_alloc::format_into(
        &mut line,
        format_args!(
            "{host} {} {} --defer-acme\ngeneration {}\n",
            renamed.email, renamed.directory, renamed.generation
        ),
    )
    .map_err(|_| invalid())?;
    match fs::remove_file(layout.approval) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => File::open(dir)?.sync_all()?,
    }
    // Public settings only. The gateway reads them under any SSH umask.
    td_fs::replace_with(layout.state, text.as_bytes(), 0o600, |f| {
        f.set_permissions(Permissions::from_mode(0o644))
    })?;
    acme::status(&renamed, layout.approval, out)?;
    writeln!(
        out,
        "renamed {} {host}",
        old.as_ref().map_or("-", |o| o.host)
    )
}

fn listen_line(layout: &Layout<'_>, out: &mut impl Write) -> io::Result<()> {
    if direct(layout)? {
        writeln!(out, "listen direct 80 443")
    } else {
        writeln!(out, "listen forwarded 8081 8444")
    }
}

fn operate(
    layout: &Layout<'_>,
    op: &str,
    words: std::str::Split<'_, char>,
    out: &mut impl Write,
) -> io::Result<()> {
    if op == "set-review-host" {
        return rename(layout, words, out);
    }
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    let origins = origins(layout, &mut a, &mut b)?;
    acme::request(origins.current(), layout.approval, op, Some(words), out)?;
    if op == "https-status" {
        listen_line(layout, out)?;
    }
    Ok(())
}

pub(super) fn activation(op: &str, words: std::str::Split<'_, char>) -> io::Result<()> {
    operate(&appliance(), op, words, &mut io::stdout().lock())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    #[test]
    fn a_child_path_fits_its_buffer_or_is_refused() {
        let mut buf = [0; 256];
        assert_eq!(
            child(Path::new("/var/home/td-git"), PASSKEY_HOST, &mut buf).unwrap(),
            Path::new("/var/home/td-git/host")
        );
        let name = "x".repeat(254);
        assert_eq!(
            child(Path::new("/"), &name, &mut buf)
                .unwrap()
                .as_os_str()
                .len(),
            256
        );
        assert!(child(Path::new("/a"), &name, &mut buf).is_err());
    }

    #[test]
    fn the_launcher_passes_through_the_fixed_service_identity() {
        let cmd = drop_to_gateway();
        assert_eq!(cmd.get_program(), "/bin/td-login");
        assert!(cmd.get_args().eq([
            "exec-service-as",
            "td-review-https",
            "--",
            "/bin/td-forge",
            "appliance",
            "review-https"
        ]));
        assert_eq!(cmd.get_envs().count(), 0);
    }

    #[test]
    fn fixed_origin_needs_terms_and_fixed_bindings() {
        let ok = "forge.test ops@example.org https://ca.invalid/directory --accept-terms\n";
        for bad in [
            ok.replace(" --accept-terms", ""),
            ok.replace("--accept-terms", "--accept-terms --git-protocol"),
            ok.replace("https://", "http://"),
            ok.replace("forge.test", "--internal-resolve"),
            ok.replace("ops@", "ops\n@"),
            ok.repeat(2),
        ] {
            assert!(parse(&bad).is_err());
        }
        let origin = parse(ok).unwrap();
        assert!(!origin.deferred);
        let args = |role: &str, inherited| {
            command(role, &origin, inherited)
                .unwrap()
                .get_args()
                .map(|s| s.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert!(command("public-https", &origin, false).is_err());
        assert_eq!(
            args("review-scgi", false),
            [
                "review-scgi",
                REPO,
                "forge.test",
                "operator",
                REVIEW_RUN,
                "--passkeys",
                appliance().passkeys.to_str().unwrap(),
                "--appliance-keys"
            ]
        );
        let gateway = |bindings: &[&'static str]| {
            let mut expected = vec![
                "forge.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
            ];
            expected.extend_from_slice(bindings);
            expected.extend_from_slice(&["--accept-terms", "--session-cookie", "__Host-td-review"]);
            expected
        };
        assert_eq!(
            args("review-https", false),
            gateway(&["0.0.0.0:8081", "0.0.0.0:8444"])
        );
        assert_eq!(args("review-https", true), gateway(&["--inherited"]));
        assert_eq!(
            appliance().gateway.join(CHECKPOINT),
            Path::new("/var/home/td-review-https/account")
        );
        let text = ok.replace("--accept-terms", "--defer-acme");
        let deferred = parse(&text).unwrap();
        assert!(deferred.deferred);
    }

    #[test]
    fn review_names_follow_the_provisioning_grammar() {
        for good in ["code.tdlinux.org", "a.b", "x-1.example.org"] {
            assert!(valid_host(good), "{good}");
        }
        let long = format!("{}.org", "a".repeat(64));
        for bad in [
            "localhost",
            "Code.tdlinux.org",
            "code..org",
            "-code.org",
            "code-.org",
            "code.tdlinux.org.",
            "code_x.org",
            "--accept-terms",
            long.as_str(),
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    /// A disposable forge `/var` in the appliance's shape.
    struct Var {
        dir: TempDir,
    }

    const ENROLLED: &str =
        "review.example.org ops@example.org https://ca.test/directory --defer-acme\n";

    impl Var {
        fn new(enrollment: Option<&str>) -> Self {
            let dir = TempDir::new("forge-var").unwrap();
            for (path, mode) in [
                ("lib/td", 0o755),
                ("lib/td/forge-acme", 0o711),
                ("home/td-review-https", 0o700),
                ("home/td-git", 0o700),
            ] {
                fs::create_dir_all(dir.join(path)).unwrap();
                fs::set_permissions(dir.join(path), Permissions::from_mode(mode)).unwrap();
            }
            if let Some(line) = enrollment {
                fs::write(dir.join("lib/td/forge-review"), line).unwrap();
            }
            Self { dir }
        }

        fn path(&self, path: &str) -> std::path::PathBuf {
            self.dir.join(path)
        }

        fn with<T>(&self, f: impl FnOnce(&Layout<'_>) -> T) -> T {
            let repo = self.path("home/td-git/repo");
            let (enrollment, state, approval, listen, gateway, passkeys) = (
                self.path("lib/td/forge-review"),
                self.path("lib/td/forge-acme/review"),
                self.path("lib/td/forge-acme/approved"),
                self.path("lib/td/forge-listen"),
                self.path("home/td-review-https"),
                self.path("home/td-git/review-passkeys"),
            );
            f(&Layout {
                enrollment: &enrollment,
                state: &state,
                approval: &approval,
                listen: &listen,
                gateway: &gateway,
                passkeys: &passkeys,
                operator: fs::metadata("/proc/self").unwrap().uid(),
                provisioner: fs::metadata("/proc/self").unwrap().uid(),
                check: None,
                repo: &repo,
                interval: Duration::from_millis(20),
            })
        }

        fn run(&self, request: &str) -> io::Result<String> {
            let mut words = request.split(' ');
            let op = words.next().unwrap();
            let mut out = Vec::new();
            self.with(|layout| operate(layout, op, words, &mut out))?;
            Ok(String::from_utf8(out).unwrap())
        }

        fn current(&self) -> Option<String> {
            self.with(|layout| {
                let mut a = [0; 2049];
                let mut b = [0; 2049];
                let origins = origins(layout, &mut a, &mut b).unwrap();
                origins.current().map(|o| o.host.to_owned())
            })
        }

        /// What the gateway would do at start, short of waiting and executing.
        fn start_gateway(&self) -> io::Result<()> {
            self.with(|layout| {
                let mut a = [0; 2049];
                let mut b = [0; 2049];
                reconcile_checkpoint(layout, &origins(layout, &mut a, &mut b)?)
            })
        }
    }

    fn digest(status: &str) -> &str {
        status.lines().next().unwrap().split_once(' ').unwrap().1
    }

    /// /var as a forge with a public origin left it: a root `forge-public`
    /// beside the review enrollment, an approval over both origins and the
    /// review gateway's checkpoint. Init removes `forge-public`; one left
    /// behind is ignored.
    #[test]
    fn a_disk_from_before_the_public_origin_comes_up_deferred_for_review() {
        const PUBLIC: &str =
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\n";
        for (listen, line) in [
            (Some("direct\n"), "listen direct 80 443\n"),
            (None, "listen forwarded 8081 8444\n"),
        ] {
            let var = Var::new(Some(ENROLLED));
            fs::write(var.path("lib/td/forge-public"), PUBLIC).unwrap();
            if let Some(listen) = listen {
                fs::write(var.path("lib/td/forge-listen"), listen).unwrap();
            }
            let both = "public code.example.org ops@example.org https://ca.test/directory\n\
                        review review.example.org ops@example.org https://ca.test/directory\n";
            let mut buf = [0; 64];
            let stale = acme::digest(both.as_bytes(), &mut buf).unwrap().to_owned();
            let approval = var.path("lib/td/forge-acme/approved");
            fs::write(&approval, &stale).unwrap();
            fs::set_permissions(&approval, Permissions::from_mode(0o644)).unwrap();
            let checkpoint = var.path("home/td-review-https/account");
            fs::write(&checkpoint, "review checkpoint").unwrap();

            let status = var.run("https-status").unwrap();
            assert_ne!(digest(&status), stale);
            assert_eq!(
                status,
                format!(
                    "deferred {}\nreview review.example.org ops@example.org https://ca.test/directory\n{line}",
                    digest(&status)
                )
            );
            assert_eq!(var.with(direct).unwrap(), listen.is_some());
            // The gateway keeps the review checkpoint and waits for approval.
            var.start_gateway().unwrap();
            assert!(checkpoint.exists());
            var.with(|layout| {
                let mut a = [0; 2049];
                let mut b = [0; 2049];
                let origins = origins(layout, &mut a, &mut b).unwrap();
                assert!(!approved(layout, origins.current().unwrap()).unwrap());
                let review = origins.current().unwrap();
                let cmd = command("review-https", review, direct(layout).unwrap()).unwrap();
                let args: Vec<_> = cmd.get_args().collect();
                assert!(args.contains(&std::ffi::OsStr::new("review.example.org")));
                assert!(!args.contains(&std::ffi::OsStr::new("code.example.org")));
            });
            var.run(&format!("enable-https {} --accept-terms", digest(&status)))
                .unwrap();
            // The old public name is free for the review origin.
            let renamed = var.run("set-review-host code.example.org").unwrap();
            assert!(renamed.ends_with("renamed review.example.org code.example.org\n"));
            var.start_gateway().unwrap();
            assert!(!checkpoint.exists());
            assert_eq!(
                fs::read_to_string(var.path("lib/td/forge-public")).unwrap(),
                PUBLIC
            );
        }
    }

    #[test]
    fn rename_defers_https_and_requires_approval_for_the_new_name() {
        let var = Var::new(Some(ENROLLED));
        assert!(var.run("set-review-host").is_err());
        assert!(var
            .run("set-review-host a.example.org b.example.org")
            .is_err());
        assert!(var.run("set-review-host Code.example.org").is_err());
        let first = var.run("https-status").unwrap();
        assert!(first.starts_with("deferred "));
        assert!(first.ends_with(
            "\nreview review.example.org ops@example.org https://ca.test/directory\nlisten forwarded 8081 8444\n"
        ));
        let old = digest(&first).to_owned();
        assert!(var
            .run(&format!("enable-https {old} --accept-terms"))
            .unwrap()
            .starts_with("enabled "));
        let renamed = var.run("set-review-host code.example.org").unwrap();
        let new = digest(&renamed).to_owned();
        assert_ne!(new, old);
        assert_eq!(
            renamed,
            format!("deferred {new}\nreview code.example.org ops@example.org https://ca.test/directory\nrenamed review.example.org code.example.org\n")
        );
        assert!(!var.path("lib/td/forge-acme/approved").exists());
        let state = var.path("lib/td/forge-acme/review");
        let stored = fs::read_to_string(&state).unwrap();
        let (line, generation) = stored.split_once('\n').unwrap();
        assert_eq!(
            line,
            "code.example.org ops@example.org https://ca.test/directory --defer-acme"
        );
        assert!(parse_generation(generation.strip_prefix("generation ").unwrap()).unwrap() > 0);
        assert_eq!(state.metadata().unwrap().mode() & 0o7777, 0o644);
        // The enrollment stays the build input and still enables review.
        assert_eq!(
            fs::read_to_string(var.path("lib/td/forge-review")).unwrap(),
            ENROLLED
        );
        assert!(var
            .run("https-status")
            .unwrap()
            .starts_with(&format!("deferred {new}\n")));
        assert!(var
            .run(&format!("enable-https {old} --accept-terms"))
            .is_err());
        assert!(var
            .run(&format!("enable-https {new} --accept-terms"))
            .unwrap()
            .starts_with(&format!("enabled {new}\n")));
        // Repeating the request changes nothing, the approval included.
        let again = var.run("set-review-host code.example.org").unwrap();
        assert!(again.starts_with(&format!("enabled {new}\n")));
        assert!(again.ends_with("unchanged code.example.org\n"));
        // Renaming back needs a new approval even for the old digest.
        let back = var.run("set-review-host review.example.org").unwrap();
        assert!(back.starts_with(&format!("deferred {old}\n")));
        assert!(!var.path("lib/td/forge-acme/approved").exists());
    }

    #[test]
    fn rename_turns_an_immediate_enrollment_into_a_deferred_one() {
        let var = Var::new(Some(&ENROLLED.replace("--defer-acme", "--accept-terms")));
        assert!(var.run("https-status").unwrap().starts_with("immediate "));
        let renamed = var.run("set-review-host code.example.org").unwrap();
        assert!(renamed.starts_with("deferred "));
        let state = fs::read_to_string(var.path("lib/td/forge-acme/review")).unwrap();
        assert!(state.contains(" --defer-acme\ngeneration "));
        // The operator cannot store an immediate origin.
        fs::write(
            var.path("lib/td/forge-acme/review"),
            state.replace("--defer-acme", "--accept-terms"),
        )
        .unwrap();
        assert!(var.run("https-status").is_err());
    }

    #[test]
    fn rename_needs_an_enrollment_and_a_trusted_operator_directory() {
        let var = Var::new(None);
        assert!(var.run("set-review-host code.example.org").is_err());
        assert!(var.run("https-status").is_err());
        assert!(!var.path("lib/td/forge-acme/review").exists());
        let var = Var::new(Some(ENROLLED));
        let acme = var.path("lib/td/forge-acme");
        fs::set_permissions(&acme, Permissions::from_mode(0o755)).unwrap();
        assert!(var.run("set-review-host code.example.org").is_err());
        fs::set_permissions(&acme, Permissions::from_mode(0o711)).unwrap();
        var.run("set-review-host code.example.org").unwrap();
        let state = var.path("lib/td/forge-acme/review");
        for mode in [0o664, 0o600] {
            fs::set_permissions(&state, Permissions::from_mode(mode)).unwrap();
            assert!(var.run("https-status").is_err());
        }
        fs::set_permissions(&state, Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&state, var.path("lib/td/forge-acme/link")).unwrap();
        assert!(var.run("https-status").is_err());
        fs::remove_file(var.path("lib/td/forge-acme/link")).unwrap();
        fs::remove_file(&state).unwrap();
        std::os::unix::fs::symlink(var.path("lib/td/forge-review"), &state).unwrap();
        assert!(var.run("https-status").is_err());
        // A name that would not fit leaves the approval in place.
        let directory = format!("https://ca.test/{}", "d".repeat(1900));
        let var = Var::new(Some(
            &ENROLLED.replace("https://ca.test/directory", &directory),
        ));
        let status = var.run("https-status").unwrap();
        var.run(&format!("enable-https {} --accept-terms", digest(&status)))
            .unwrap();
        let host = format!(
            "{}.{}.{}.org",
            "a".repeat(60),
            "b".repeat(60),
            "c".repeat(60)
        );
        assert!(var.run(&format!("set-review-host {host}")).is_err());
        assert!(var.run("https-status").unwrap().starts_with("enabled "));
    }

    #[test]
    fn a_crash_at_any_point_of_a_rename_leaves_a_consistent_origin() {
        let var = Var::new(Some(ENROLLED));
        let status = var.run("https-status").unwrap();
        let old = digest(&status).to_owned();
        var.run(&format!("enable-https {old} --accept-terms"))
            .unwrap();
        // The approval was removed but the new origin not yet written.
        fs::remove_file(var.path("lib/td/forge-acme/approved")).unwrap();
        assert_eq!(var.current().as_deref(), Some("review.example.org"));
        assert!(var
            .run("https-status")
            .unwrap()
            .starts_with(&format!("deferred {old}\n")));
        // A replacement left behind no more than its temporary.
        fs::write(
            var.path("lib/td/forge-acme/.td-replace.1.0.tmp"),
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\n",
        )
        .unwrap();
        assert_eq!(var.current().as_deref(), Some("review.example.org"));
        // Repeating the request completes it.
        var.run("set-review-host code.example.org").unwrap();
        assert_eq!(var.current().as_deref(), Some("code.example.org"));
        assert!(var.run("https-status").unwrap().starts_with("deferred "));
    }

    #[test]
    fn the_gateway_starts_a_fresh_checkpoint_for_a_new_name() {
        let var = Var::new(Some(ENROLLED));
        let checkpoint = var.path("home/td-review-https/account");
        let record = var.path("home/td-review-https/origin");
        // A checkpoint from before the record exists belongs to the enrollment.
        fs::write(&checkpoint, "review.example.org checkpoint").unwrap();
        var.start_gateway().unwrap();
        assert!(checkpoint.exists());
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "review review.example.org ops@example.org https://ca.test/directory\ngeneration 0\n"
        );
        assert_eq!(record.metadata().unwrap().mode() & 0o7777, 0o600);
        var.start_gateway().unwrap();
        assert!(checkpoint.exists());
        var.run("set-review-host code.example.org").unwrap();
        var.start_gateway().unwrap();
        assert!(!checkpoint.exists());
        assert!(fs::read_to_string(&record)
            .unwrap()
            .starts_with("review code.example.org "));
        // The new name's own checkpoint survives later starts.
        fs::write(&checkpoint, "code.example.org checkpoint").unwrap();
        var.start_gateway().unwrap();
        assert!(checkpoint.exists());
        // A crash after the removal but before the record repeats the removal.
        var.run("set-review-host review.example.org").unwrap();
        fs::remove_file(&checkpoint).unwrap();
        var.start_gateway().unwrap();
        assert!(fs::read_to_string(&record)
            .unwrap()
            .starts_with("review review.example.org "));
        // A rename before the gateway ever kept a record still discards
        // the enrollment's checkpoint.
        let var = Var::new(Some(ENROLLED));
        let checkpoint = var.path("home/td-review-https/account");
        fs::write(&checkpoint, "review.example.org checkpoint").unwrap();
        var.run("set-review-host code.example.org").unwrap();
        var.start_gateway().unwrap();
        assert!(!checkpoint.exists());
    }

    #[test]
    fn a_rename_changes_the_origin_even_back_to_the_same_name() {
        let var = Var::new(Some(ENROLLED));
        var.with(|layout| {
            let mut a = [0; 2049];
            let mut b = [0; 2049];
            let first = origins(layout, &mut a, &mut b).unwrap();
            let review = *first.current().unwrap();
            assert!(unchanged(layout, &review));
            let mut out = Vec::new();
            for host in ["code.example.org", "review.example.org"] {
                rename(layout, host.split(' '), &mut out).unwrap();
            }
            // The same name, but a later generation.
            assert!(!unchanged(layout, &review));
            let mut a = [0; 2049];
            let mut b = [0; 2049];
            let origins = origins(layout, &mut a, &mut b).unwrap();
            let back = origins.current().unwrap();
            assert_eq!(back.host, review.host);
            assert!(back.generation > 0 && back.deferred);
            fs::write(layout.state, "damaged").unwrap();
            assert!(!unchanged(layout, back));
        });
    }

    #[test]
    fn the_operator_state_names_the_host_only() {
        let var = Var::new(Some(ENROLLED));
        let state = var.path("lib/td/forge-acme/review");
        for text in [
            // Another contact or issuer.
            "code.example.org evil@example.org https://ca.test/directory --defer-acme\ngeneration 1\n",
            "code.example.org ops@example.org https://evil.test/directory --defer-acme\ngeneration 1\n",
            // Immediate, without or with a malformed generation.
            "code.example.org ops@example.org https://ca.test/directory --accept-terms\ngeneration 1\n",
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\n",
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\ngeneration 01\n",
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\ngeneration 1\nmore\n",
        ] {
            fs::write(&state, text).unwrap();
            fs::set_permissions(&state, Permissions::from_mode(0o644)).unwrap();
            assert!(var.run("https-status").is_err(), "{text}");
        }
        fs::write(
            &state,
            "code.example.org ops@example.org https://ca.test/directory --defer-acme\ngeneration 7\n",
        )
        .unwrap();
        assert_eq!(var.current().as_deref(), Some("code.example.org"));
    }

    #[test]
    fn a_rename_replaces_a_stored_origin_it_cannot_read() {
        let var = Var::new(Some(ENROLLED));
        let state = var.path("lib/td/forge-acme/review");
        for damage in ["damaged", "wrong mode"] {
            fs::write(&state, "damaged\n").unwrap();
            let mode = if damage == "wrong mode" { 0o666 } else { 0o644 };
            fs::set_permissions(&state, Permissions::from_mode(mode)).unwrap();
            assert!(var.run("https-status").is_err());
            // The new name is still checked first.
            assert!(var.run("set-review-host Bad.example.org").is_err());
            let out = var.run("set-review-host code.example.org").unwrap();
            assert!(out.ends_with("renamed - code.example.org\n"), "{out}");
            assert!(var.run("https-status").unwrap().starts_with("deferred "));
            assert_eq!(state.metadata().unwrap().mode() & 0o7777, 0o644);
        }
    }

    /// Runs one launcher on a thread and renames the origin under it.
    fn launch_and_rename(var: &Var, launch: impl FnOnce(&Layout<'_>) -> io::Result<()> + Send) {
        std::thread::scope(|s| {
            let launcher = s.spawn(|| var.with(launch));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!launcher.is_finished());
            var.run("set-review-host code.example.org").unwrap();
            let renamed = std::time::Instant::now();
            launcher.join().unwrap().unwrap();
            // Within a few polls, not the appliance's five seconds.
            assert!(renamed.elapsed() < Duration::from_secs(3));
        });
    }

    #[test]
    fn a_rename_ends_the_running_service_and_the_launcher_exits_cleanly() {
        let var = Var::new(Some(ENROLLED));
        launch_and_rename(&var, |layout| {
            let mut a = [0; 2049];
            let mut b = [0; 2049];
            let origins = origins(layout, &mut a, &mut b)?;
            let mut child = Command::new("/bin/sleep");
            child.arg("60");
            supervise(layout, origins.current().ok_or_else(invalid)?, child)
        });
        // A service that ends by itself is a failure for td-svc to back off.
        var.with(|layout| {
            let mut a = [0; 2049];
            let mut b = [0; 2049];
            let origins = origins(layout, &mut a, &mut b).unwrap();
            let mut child = Command::new("/bin/sleep");
            child.arg("0");
            assert!(supervise(layout, origins.current().unwrap(), child).is_err());
        });
    }

    #[test]
    fn a_rename_ends_a_launcher_still_waiting_to_start() {
        // The gateway waits for approval of the deferred origin.
        let var = Var::new(Some(ENROLLED));
        launch_and_rename(&var, |layout| serve(layout, "review-https"));
        // The handler waits for the repository.
        let var = Var::new(Some(ENROLLED));
        launch_and_rename(&var, |layout| serve(layout, "review-scgi"));
        assert!(!var.path("home/td-git/review-passkeys").exists());
    }

    #[test]
    fn a_new_generation_makes_the_handler_reset_its_passkeys() {
        let var = Var::new(Some(ENROLLED));
        let reconcile = |var: &Var| {
            var.with(|layout| {
                let mut a = [0; 2049];
                let mut b = [0; 2049];
                reconcile_passkeys(layout, &origins(layout, &mut a, &mut b)?)
            })
        };
        let dir = var.path("home/td-git/review-passkeys");
        let host = dir.join("host");
        let generation = dir.join("generation");
        // A store from before either record belongs to the enrollment.
        td_fs::private_dir(&dir).unwrap();
        reconcile(&var).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "review.example.org");
        assert_eq!(fs::read_to_string(&generation).unwrap(), "0\n");
        reconcile(&var).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "review.example.org");
        // A rename and its reversal keep the host but not the passkeys.
        var.run("set-review-host code.example.org").unwrap();
        var.run("set-review-host review.example.org").unwrap();
        reconcile(&var).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "");
        let current = fs::read_to_string(&generation).unwrap();
        assert_ne!(current, "0\n");
        // The handler records its host after the reset; a later start of
        // the same generation keeps it.
        td_fs::replace(&host, b"review.example.org", 0o600).unwrap();
        reconcile(&var).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "review.example.org");
        // A crash after emptying the host but before the generation repeats.
        var.run("set-review-host code.example.org").unwrap();
        td_fs::replace(&host, b"", 0o600).unwrap();
        reconcile(&var).unwrap();
        assert_eq!(fs::read_to_string(&host).unwrap(), "");
        assert_ne!(fs::read_to_string(&generation).unwrap(), current);
        // A launcher creates the store, so its first generation is recorded.
        let var = Var::new(Some(ENROLLED));
        var.run("set-review-host code.example.org").unwrap();
        reconcile(&var).unwrap();
        let dir = var.path("home/td-git/review-passkeys");
        assert_ne!(fs::read_to_string(dir.join("generation")).unwrap(), "0\n");
    }
}
