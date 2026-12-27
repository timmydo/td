//! Verified Git snapshots, transactional branch updates and pinned fetches.
#![forbid(unsafe_code)]

use std::env;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use td_alloc::{filled_vec, Alloc, Reservations};
use td_git::pack::{self, Id};
use td_git::{request_length, Fetch, Final, Format, Reply, Tip, MAX_PAYLOAD};
use td_primitives::sha::{sha1, Digest, Sha256};

mod appliance;
mod html;
mod job_runtime;
mod keys;
mod memory;
mod meter;
mod repository;
mod scgi;
mod snapshot;
mod workers;

static TIMINGS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| env::var_os("TD_FORGE_TIMINGS").is_some());

fn timed<T>(stage: &'static str, run: impl FnOnce() -> T) -> T {
    if !*TIMINGS {
        return run();
    }
    let start = std::time::Instant::now();
    let result = run();
    report_time(stage, start.elapsed());
    result
}

fn report_time(stage: &'static str, elapsed: std::time::Duration) {
    // The Git client shares this pipe. Emit one complete timing record.
    if let Ok(line) = td_alloc::format_into(
        &mut [0; 128],
        format_args!("td-forge-stage {stage} {} us\n", elapsed.as_micros()),
    ) {
        let _ = io::stderr().lock().write_all(line.as_bytes());
    }
}

fn hash(format: Format, data: &[u8]) -> Id {
    match format {
        Format::Sha1 => Id::Sha1(sha1(data)),
        Format::Sha256 => Id::Sha256(Sha256::digest(data)),
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// Operator paths are stable. Reject a FIFO before open can wait for a writer.
fn open_input(path: &Path) -> io::Result<File> {
    let meta = path.metadata()?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(invalid());
    }
    File::open(path)
}

fn directory(path: &Path) -> io::Result<File> {
    if !path.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let dir = File::open(path)?;
    if !dir.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(dir)
}

fn header<'a>(source: &mut impl Read, buf: &'a mut [u8]) -> io::Result<Tip<'a>> {
    let mut newline = false;
    for (i, byte) in buf.iter_mut().enumerate() {
        source.read_exact(std::slice::from_mut(byte))?;
        if newline && *byte == b'\n' {
            return Tip::from_bundle(buf.get(..=i).ok_or_else(invalid)?).ok_or_else(invalid);
        }
        newline = *byte == b'\n';
    }
    Err(invalid())
}

fn packet(out: &mut impl Write, fields: &[&str]) -> io::Result<()> {
    let len = fields.iter().map(|s| s.len()).sum::<usize>() + 5;
    write!(out, "{len:04x}")?;
    for field in fields {
        out.write_all(field.as_bytes())?;
    }
    out.write_all(b"\n")
}

fn read_packet<'a>(input: &mut impl Read, body: &'a mut [u8; MAX_PAYLOAD]) -> io::Result<&'a [u8]> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let n = request_length(&len).ok_or_else(invalid)?;
    let payload = body.get_mut(..n).ok_or_else(invalid)?;
    input.read_exact(payload)?;
    Ok(payload)
}

fn serve(
    mut source: impl Read,
    size: u64,
    input: impl Read,
    mut out: impl Write,
) -> io::Result<()> {
    let mut buf = [0; 512];
    let mut limited = source.by_ref().take(size);
    let tip = header(&mut limited, &mut buf)?;
    let mut prefix = [0; 12];
    let pack_size = limited.limit();
    limited.read_exact(&mut prefix)?;
    if !tip.accepts_pack(&prefix, pack_size) {
        return Err(invalid());
    }
    advertise(tip, false, &mut out)?;
    let mut fetch = Fetch::new(tip);
    match exchange(
        &mut fetch,
        input,
        &mut out,
        |_| Ok::<_, io::Error>(false),
        false,
    )? {
        Transfer::Finish => Ok(()),
        Transfer::Haves => Err(invalid()),
        Transfer::Send => {
            out.write_all(&prefix)?;
            copy_exact(limited, pack_size - 12, &mut out)
        }
    }
}

fn copy_exact(source: impl Read, size: u64, out: &mut impl Write) -> io::Result<()> {
    if io::copy(&mut source.take(size), out)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    out.flush()
}

enum Transfer {
    /// The client hung up after the advertisement.
    Finish,
    /// The wants are read and haves follow.
    Haves,
    /// The final line is written; the pack follows.
    Send,
}

/// Advertise one tip as HEAD and its branch, with negotiation when the
/// caller can send what a client holding any common commit lacks.
fn advertise(tip: Tip<'_>, negotiating: bool, mut out: impl Write) -> io::Result<()> {
    packet(
        &mut out,
        &[
            tip.id(),
            " HEAD\0ofs-delta",
            if negotiating { " " } else { "" },
            if negotiating { td_git::NEGOTIATION } else { "" },
            " symref=HEAD:",
            tip.reference(),
            " object-format=",
            tip.format().name(),
        ],
    )?;
    packet(&mut out, &[tip.id(), " ", tip.reference()])?;
    out.write_all(b"0000")?;
    out.flush()
}

fn ack(out: &mut impl Write, id: Id, kind: &str) -> io::Result<()> {
    let mut buf = [0; 64];
    let id = td_alloc::format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
    packet(out, &["ACK ", id, kind])
}

/// Answer the client's wants and haves after the advertisement, asking
/// `known` about each have. With `until_haves` return once the wants
/// are complete, so the caller can open what `known` consults.
fn exchange<E: From<io::Error>>(
    fetch: &mut Fetch<'_>,
    mut input: impl Read,
    mut out: impl Write,
    mut known: impl FnMut(Id) -> Result<bool, E>,
    until_haves: bool,
) -> Result<Transfer, E> {
    let mut body = [0; MAX_PAYLOAD];
    loop {
        if until_haves && fetch.negotiating_haves() {
            return Ok(Transfer::Haves);
        }
        let payload = read_packet(&mut input, &mut body)?;
        let reply = fetch.receive(payload, &mut known)?.ok_or_else(invalid)?;
        match reply {
            Reply::Finish => return Ok(Transfer::Finish),
            Reply::ReadMore => continue,
            Reply::Ack(id) => ack(&mut out, id, "")?,
            Reply::Common(id) => ack(&mut out, id, " common")?,
            Reply::Ready(id) => ack(&mut out, id, " ready")?,
            Reply::Nak(ready) => {
                if let Some(id) = ready {
                    ack(&mut out, id, " ready")?;
                }
                out.write_all(b"0008NAK\n")?;
            }
            Reply::Send(last) => {
                match last {
                    Final::Ack(id) => ack(&mut out, id, "")?,
                    Final::Nak => out.write_all(b"0008NAK\n")?,
                    Final::Silent => {}
                }
                return Ok(Transfer::Send);
            }
        }
        out.flush()?;
    }
}

enum Failure {
    Io(io::Error),
    Pack(pack::Error),
    Refs(td_git::refs::Error),
    BadBranch,
    AccessDenied,
    MissingBranch,
    KeyExists,
    MissingKey,
    MissingSubmission,
    MissingTask,
    PrefixTask,
    MissingCandidate,
    MissingReport,
    MissingLanding,
    MissingMirror,
    MirrorBinding,
    MirrorDiverged(Option<Id>),
    MirrorTransport,
    MirrorProbe,
    MirrorRefused,
    MainMoved,
    NoChange,
    Packed,
    NoGain,
    StaleTip,
    MergeCommit,
    NoSelection,
    Draft,
    /// Why a review or an approval cannot be asked for or given, in words of
    /// its own.
    Review(&'static str),
    /// Why nothing lands of a branch by itself now, and what lifts that.
    Barred(String, &'static str),
    /// Why a branch that was named to land cannot.
    Unlandable(repository::integrate::Stop),
    Issue(repository::issues::Refused),
    IssueFiled(io::Error),
    ExtraHeaders(Id),
    CandidateMismatch,
    /// The replay merged a file by lines and no full check ran on it.
    MergeUnchecked,
    ChecksPass,
    Conflict(Id, Vec<u8>),
    PathLimit,
    Config,
    /// The database's socket is missing, refused or not to be trusted.
    Unreached(io::Error),
    Database(td_db_client::client::Error),
    Uncertain(td_db_client::client::Error),
    Committed(io::Error),
    Prepared(io::Error),
    CheckTransport(Id),
    /// A slot marks a job the forge does not know for this builder.
    CheckUnknown(Id),
    /// The forge ended a running job, and its guest was stopped.
    CheckEnded(Id),
    CheckDelivered(Id, io::Error),
    CheckStarted(io::Error),
    /// A verified index is being rebuilt; the read is refused meanwhile.
    Indexing,
    /// Main would outgrow what this machine can verify.
    Full(repository::Room),
    Usage,
}

impl Failure {
    /// Whether the forge has no room for the result, which says nothing of
    /// the branch that asked: the machine's memory, or the most a stored
    /// snapshot may hold.
    fn is_full(&self) -> bool {
        matches!(
            self,
            Self::Full(_) | Self::Pack(pack::Error::Exceeds(pack::Bound::Snapshot))
        )
    }
}

impl From<td_git::refs::Error> for Failure {
    fn from(e: td_git::refs::Error) -> Self {
        Self::Refs(e)
    }
}

impl From<pack::Error> for Failure {
    fn from(e: pack::Error) -> Self {
        Self::Pack(e)
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn require_eof(mut source: impl Read) -> io::Result<()> {
    loop {
        match source.read(&mut [0]) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn bundle<'a>(
    admission: &impl Reservations,
    source: impl Read,
    size: u64,
    buf: &'a mut [u8; 512],
) -> Result<(Tip<'a>, Vec<u8>), Failure> {
    let mut limited = source.take(size);
    let tip = header(&mut limited, buf)?;
    if limited.limit() > pack::MAX_SNAPSHOT as u64 {
        return Err(Failure::Pack(pack::Error::Exceeds(pack::Bound::Snapshot)));
    }
    let mut bytes = filled_vec(admission, limited.limit() as usize, 0)
        .map_err(|_| Failure::Pack(pack::Error::Allocation))?;
    limited.read_exact(&mut bytes)?;
    require_eof(limited.into_inner())?;
    Ok((tip, bytes))
}

fn verify(
    admission: &(impl Reservations + Sync),
    source: impl Read,
    size: u64,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let (tip, bytes) = bundle(admission, source, size, &mut buf)?;
    // The operator chose this file; the per-entry caps still apply.
    let verified = tip
        .time_bounded()
        .verify_with(admission, &bytes, hash, &workers::Threads)?;
    let objects = verified.objects();
    let deltas = objects.iter().filter(|o| o.depth > 0).count();
    writeln!(
        out,
        "{} {} {} {} objects {} deltas",
        tip.format().name(),
        tip.id(),
        tip.reference(),
        objects.len(),
        deltas
    )?;
    Ok(out.flush()?)
}

fn run() -> Result<(), Failure> {
    let mut args = env::args_os().skip(1);
    let (Some(command), Some(path)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    if command == "serve-backup" {
        let (Some(run), Some(repo), None) = (args.next(), args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let word = |value: std::ffi::OsString| value.into_string().map_err(|_| Failure::Usage);
        appliance::backup::serve(&word(path)?, &word(run)?, &word(repo)?)?;
        return Ok(());
    }
    if command == "-c" || command == "appliance" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let role = path.to_str().ok_or(Failure::Usage)?;
        if command == "-c" {
            appliance::session(role)?
        } else {
            appliance::service(role)?
        }
        return Ok(());
    }
    let admission = Alloc::UNLIMITED;
    if command == "worker" {
        return repository::integrate::managed::run(path.to_str().ok_or(Failure::Usage)?, args);
    }
    if command == "reviewer" {
        let op = path.to_str().ok_or(Failure::Usage)?;
        return repository::integrate::reviewer::run(&admission, op, args);
    }
    let out = io::stdout().lock();
    if let Some(
        op @ ("ssh" | "ssh-reviewer" | "set-agent" | "agents" | "agent-pushes" | "assign-task"
        | "task"),
    ) = command.to_str()
    {
        return repository::ssh::run(&admission, op, Path::new(&path), args, out);
    }
    // Keys belong to the store; REPO keeps the command line uniform.
    if let Some(op @ ("add-key" | "remove-key" | "list-keys" | "sync-keys")) = command.to_str() {
        return repository::keys::run(&admission, op, args, out);
    }
    if let Some(op) = command
        .to_str()
        .filter(|op| repository::issues::COMMANDS.contains(op))
    {
        return repository::issues::run(op, args, out);
    }
    if command == "ready-runner" {
        return repository::integrate::ready::runner(&admission, &path, args, out);
    }
    if command == "work-checks" || command == "work-ready" {
        return repository::integrate::worker(
            &admission,
            command == "work-ready",
            &path,
            args,
            out,
            repository::integrate::managed::Mode::Manual,
        );
    }
    if let Some(
        op @ ("land"
        | "land-now"
        | "publish"
        | "publish-through"
        | "publish-queue"
        | "publish-live"
        | "add-mirror"
        | "mirrors"
        | "mirror-status"
        | "mirror-log"
        | "resume-mirror"
        | "prepare-queue"
        | "prepare-live"
        | "serve-ready"
        | "check-report"
        | "serve-builder"
        | "builder-status"
        | "job-builder"
        | "builders"
        | "builder-log"
        | "set-builder"
        | "serve-check"
        | "check-queue"
        | "run-check"
        | "retry-check"
        | "free-checks"
        | "claim-check"
        | "complete-check"
        | "job-log"
        | "queue"
        | "review-scgi"
        | "register-passkey"
        | "revoke-passkeys"
        | "pair-review"
        | "revoke-review"
        | "reviews"
        | "review-request"
        | "review-auto"
        | "set-review-auto"
        | "review-cgi"
        | "comment"
        | "request-changes"
        | "feedback"
        | "review-audit"
        | "landing-log"
        | "landing-policy"
        | "land-when-ready"
        | "cancel-landing"
        | "hold-landing"
        | "release-landing"
        | "front-landing"
        | "standing-approvals"
        | "pause-landing"
        | "resume-landing"
        | "land-ready"
        | "landed-bundle"
        | "candidate-bundle"
        | "candidate-diff"
        | "candidate-diff-series"
        | "candidate-series"
        | "approve"
        | "override-checks"
        | "set-main"
        | "main-size"
        | "repack-main"
        | "candidate-status"
        | "main-policy"
        | "protect-main"
        | "prepare"
        | "candidate-log"),
    ) = command.to_str()
    {
        return repository::integrate::run(&admission, op, Path::new(&path), args, out);
    }
    if let Some(op @ ("start-check" | "finish-check" | "check-status" | "check-log")) =
        command.to_str()
    {
        return repository::checks::run(op, Path::new(&path), args, out);
    }
    if command == "review-log" || command == "mark-review" {
        let (Some(name), Some(pin)) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let pin = repository::Pin::parse(&name, &pin)?;
        return match (command.to_str(), args.next(), args.next(), args.next()) {
            (Some("review-log"), None, None, None) => {
                repository::triage::log(Path::new(&path), pin, out)
            }
            (Some("mark-review"), Some(previous), Some(state), None) => repository::triage::mark(
                Path::new(&path),
                pin,
                previous.to_str().ok_or(Failure::Usage)?,
                state.to_str().ok_or(Failure::Usage)?,
            ),
            _ => Err(Failure::Usage),
        };
    }
    if command == "update-refs" {
        return repository::update(&admission, Path::new(&path), args);
    }
    let cat = match command.to_str() {
        Some("cat-path") => Some(repository::Cat::Path),
        Some("cat-paths") => Some(repository::Cat::Paths),
        Some("cat-blobs") => Some(repository::Cat::Blobs),
        _ => None,
    };
    if let Some(mode) = cat {
        let (Some(name), Some(expected)) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        return repository::cat(
            &admission,
            Path::new(&path),
            name.to_str().ok_or(Failure::Usage)?,
            expected.to_str().ok_or(Failure::Usage)?,
            args,
            mode,
            out,
        );
    }
    if let Some(
        op @ ("landing-trees"
        | "landing-diff"
        | "landing-diff-series"
        | "landing-series"
        | "landing-bundle"),
    ) = command.to_str()
    {
        let (Some(topic), Some(expected), Some(target), Some(against), Some(through)) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(Failure::Usage);
        };
        let extra = args.next();
        let expected_candidate = if op == "landing-bundle" {
            Some(args.next().ok_or(Failure::Usage)?)
        } else {
            None
        };
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let pin = repository::Pin::parse(&topic, &expected)?;
        let mode = match (op, extra.as_deref()) {
            ("landing-trees", None) => repository::Landing::Trees,
            ("landing-diff", None) => repository::Landing::Diff,
            ("landing-diff-series", None) => repository::Landing::Series,
            ("landing-series" | "landing-bundle", Some(who)) => {
                let who = td_git::object::Committer::parse(who.as_encoded_bytes())
                    .ok_or(Failure::Usage)?;
                if let Some(id) = &expected_candidate {
                    repository::Landing::Bundle(
                        who,
                        pin.parse_id(id.to_str().ok_or(Failure::Usage)?)?,
                    )
                } else {
                    repository::Landing::Commits(who, None)
                }
            }
            _ => return Err(Failure::Usage),
        };
        return repository::landing(
            &admission,
            Path::new(&path),
            pin,
            (
                target.to_str().ok_or(Failure::Usage)?,
                against.to_str().ok_or(Failure::Usage)?,
            ),
            through.to_str().ok_or(Failure::Usage)?,
            mode,
            out,
        );
    }
    let review = match command.to_str() {
        Some("review-base") => Some(repository::Review::Base),
        Some("review-overlap") => Some(repository::Review::Overlap),
        _ => None,
    };
    if let Some(mode) = review {
        let (Some(topic), Some(expected), Some(target), Some(against), None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(Failure::Usage);
        };
        return repository::review(
            &admission,
            Path::new(&path),
            (
                topic.to_str().ok_or(Failure::Usage)?,
                expected.to_str().ok_or(Failure::Usage)?,
            ),
            (
                target.to_str().ok_or(Failure::Usage)?,
                against.to_str().ok_or(Failure::Usage)?,
            ),
            mode,
            out,
        );
    }
    if command == "fsck" {
        let (Some(name), Some(expected), None) = (args.next(), args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        return repository::fsck(
            &admission,
            Path::new(&path),
            name.to_str().ok_or(Failure::Usage)?,
            expected.to_str().ok_or(Failure::Usage)?,
        );
    }
    let comparison = match command.to_str() {
        Some("series") => Some(repository::Comparison::Series),
        Some("diff-series") => Some(repository::Comparison::SeriesPaths),
        Some("diff-paths") => Some(repository::Comparison::Paths),
        Some("diff-commit") => Some(repository::Comparison::Commit),
        _ => None,
    };
    if let Some(mode) = comparison {
        let (Some(name), Some(expected), Some(revision), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        return repository::compare(
            &admission,
            Path::new(&path),
            name.to_str().ok_or(Failure::Usage)?,
            expected.to_str().ok_or(Failure::Usage)?,
            revision.to_str().ok_or(Failure::Usage)?,
            mode,
            out,
        );
    }
    if command == "fork-ref" {
        let (Some(source), Some(expected), Some(name), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        return repository::fork(
            &admission,
            Path::new(&path),
            source.to_str().ok_or(Failure::Usage)?,
            expected.to_str().ok_or(Failure::Usage)?,
            name.to_str().ok_or(Failure::Usage)?,
        );
    }
    let extra = args.next();
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    if command == "inbox" && extra.is_none() {
        return repository::submissions(Path::new(&path), None, out);
    }
    if let Some(extra) = extra {
        if command == "triage" {
            return repository::triage::list(
                Path::new(&path),
                extra.to_str().ok_or(Failure::Usage)?,
                out,
            );
        }
        if command == "submission-log" {
            return repository::submissions(
                Path::new(&path),
                Some(extra.to_str().ok_or(Failure::Usage)?),
                out,
            );
        }
        if command == "init" {
            return repository::init(Path::new(&path), extra.to_str().ok_or(Failure::Usage)?);
        }
        if command == "upload-ref" {
            return repository::upload(
                &admission,
                Path::new(&extra),
                path.to_str().ok_or(Failure::Usage)?,
                io::stdin().lock(),
                out,
            );
        }
        if command == "receive-pack" {
            return repository::receive(
                &admission,
                Path::new(&extra),
                path.to_str().ok_or(Failure::Usage)?,
                io::stdin().lock(),
                out,
            );
        }
        if command == "import-bundle" {
            snapshot::import(&admission, Path::new(&path), Path::new(&extra))?;
            return Ok(());
        }
        if command == "cat-object" {
            let directory = directory(Path::new(&path))?;
            return snapshot::cat(
                &admission,
                &directory,
                extra.to_str().ok_or(Failure::Usage)?,
                out,
            );
        }
        return Err(Failure::Usage);
    }
    if command == "show-ref" || command == "ref-log" {
        return repository::list(Path::new(&path), command == "ref-log", out);
    }
    if command != "upload-pack" && command != "verify-bundle" {
        return Err(Failure::Usage);
    }
    let file = open_input(Path::new(&path))?;
    let meta = file.metadata()?;
    if command == "upload-pack" && meta.is_dir() {
        return snapshot::upload(&file, io::stdin().lock(), out);
    }
    if !meta.is_file() {
        return Err(invalid().into());
    }
    if command == "verify-bundle" {
        return verify(&admission, file, meta.len(), out);
    }
    Ok(serve(file, meta.len(), io::stdin().lock(), out)?)
}

fn main() -> ExitCode {
    let mut argv = env::args_os().skip(1);
    let first = argv.next();
    let result = if first.as_deref() == Some(std::ffi::OsStr::new("ready-vm-init"))
        && argv.next().is_none()
    {
        repository::integrate::ready::init()
    } else if first.as_deref() == Some(std::ffi::OsStr::new("ready-vm-guest"))
        && argv.next().is_none()
    {
        repository::integrate::ready::guest()
    } else if first.as_deref() == Some(std::ffi::OsStr::new("ready-child")) {
        if argv.next().is_none() {
            repository::integrate::ready::child()
        } else {
            Err(Failure::Usage)
        }
    } else if first.as_deref() == Some(std::ffi::OsStr::new("reviewer-child")) {
        repository::integrate::reviewer::child(argv)
    } else {
        timed("command", run).map(|()| ExitCode::SUCCESS)
    };
    meter::report();
    match result {
        Ok(code) => code,
        Err(e) => {
            let mut err = io::stderr().lock();
            if !matches!(e, Failure::Usage) {
                let _ = err.write_all(b"td-forge: ");
            }
            let _ = report(&e, &mut err);
            ExitCode::FAILURE
        }
    }
}

/// What failed, as the rest of one log line. Usage is the usage line.
fn report(e: &Failure, err: &mut impl Write) -> io::Result<()> {
    match e {
        Failure::Io(e) | Failure::Unreached(e) => writeln!(err, "{e}"),
        Failure::Pack(pack::Error::NotDirectory) => writeln!(err, "no directory at that repository path"),
        Failure::Pack(pack::Error::NotFile) => writeln!(err, "no file at that repository path"),
        Failure::Pack(pack::Error::NonLinear) => writeln!(err, "expected a linear commit series reaching a common base"),
        Failure::Pack(pack::Error::Exceeds(bound @ (pack::Bound::Depth | pack::Bound::Chain))) => writeln!(err, "pack rejected: over the {bound} limit; send shorter delta chains, as `git -c pack.depth=50 push` does"),
        Failure::Pack(pack::Error::Exceeds(bound)) => writeln!(err, "pack rejected: over the {bound} limit"),
        Failure::Pack(e) => writeln!(err, "pack rejected ({e:?})"),
        Failure::Refs(e) => writeln!(err, "repository transaction rejected ({e:?})"),
        Failure::AccessDenied => writeln!(err, "access denied"),
        Failure::BadBranch => writeln!(err, "invalid branch name"),
        Failure::MirrorBinding => writeln!(err, "transport differs from registered mirror"),
        Failure::MirrorDiverged(Some(id)) => writeln!(err, "mirror main diverged at {id}"),
        Failure::MirrorDiverged(None) => writeln!(err, "mirror main is missing"),
        Failure::MirrorProbe => writeln!(err, "mirror probe failed, check the transport before resuming"),
        Failure::MirrorRefused => writeln!(err, "the destination refused the rewrite of main, inspect mirror-log and retry with publish once it accepts"),
        Failure::MainMoved => writeln!(err, "main is not at the expected commit"),
        Failure::NoChange => writeln!(err, "main is already at that commit"),
        Failure::Packed => writeln!(err, "main is already one pack"),
        Failure::NoGain => writeln!(err, "a repack would not shrink main's packs"),
        Failure::Indexing => writeln!(err, "the repository is being indexed, retry shortly"),
        Failure::Full(room) => writeln!(err, "{room}"),
        Failure::MirrorTransport => writeln!(err, "publication unconfirmed, inspect mirror-status and mirror-log before retrying"),
        Failure::MissingMirror => writeln!(err, "unknown mirror"),
        Failure::MissingLanding => writeln!(err, "no completed landing for this ticket"),
        Failure::MissingCandidate => writeln!(err, "candidate not found for this ticket"),
        Failure::MissingReport => writeln!(err, "no check output for this job on a branch this key writes"),
        Failure::MissingTask => writeln!(err, "task not found for this agent and version"),
        Failure::PrefixTask => writeln!(err, "a task needs a grant for exactly one branch"),
        Failure::MissingSubmission => writeln!(err, "submission not found for this branch, revision and tip"),
        Failure::MissingBranch => writeln!(err, "branch not found"),
        Failure::KeyExists => writeln!(err, "that key is already delegated"),
        Failure::MissingKey => writeln!(err, "no delegated key matches"),
        Failure::StaleTip => writeln!(err, "branch tip does not match the expected commit"),
        Failure::MergeUnchecked => writeln!(
            err,
            "the replay merged files main also changed, and no full check passed on the result; use land-when-ready or rebase the branch"
        ),
        Failure::CandidateMismatch => writeln!(err, "replay does not match the expected candidate"),
        Failure::ChecksPass => writeln!(err, "the checks already pass; approve normally"),
        Failure::ExtraHeaders(id) => writeln!(err, "cannot rewrite extra headers on commit {id}"),
        Failure::NoSelection => writeln!(err, "select a commit in the unlanded series"),
        Failure::Draft => writeln!(err, "a draft is never prepared; push it without the draft/ prefix"),
        Failure::Review(why) => writeln!(err, "{why}"),
        Failure::Unlandable(why) => writeln!(err, "{why}"),
        Failure::Barred(topic, why) => writeln!(
            err,
            "only an automatic landing needs that check, and {topic} {why}"
        ),
        Failure::Issue(refused) => writeln!(err, "{refused}"),
        Failure::IssueFiled(e) => writeln!(err, "the issue is filed but its number was not delivered ({e}): list the issues"),
        Failure::Conflict(id, path) => writeln!(err, "replay conflict at commit {id} on {}", path.escape_ascii()),
        Failure::MergeCommit => writeln!(err, "diff-commit cannot choose a parent for a merge commit"),
        Failure::PathLimit => writeln!(err, "repository path exceeds 4096 bytes or 64 components"),
        Failure::Config => writeln!(err, "set TD_FORGE_RUN to the absolute td-db run directory"),
        Failure::Database(e) => writeln!(err, "database: {e}"),
        Failure::Uncertain(e) => writeln!(err, "unknown transaction outcome ({e}), inspect task for assignments or agents and agent-pushes for grants or list-keys for delegated keys or issues and issue-areas for the issue list or ref-log and show-ref for refs or check-log and job-log for checks or feedback and review-log for review decisions or reviews for agents' reviews or mirror-status and mirror-log for mirrors or builders and builder-log for capacity or main-policy, candidate-log, candidate-status and landing-log for integration before retrying"),
        Failure::CheckStarted(e) => writeln!(err, "check started but attempt delivery failed ({e}), inspect check-log and job-log before retrying"),
        Failure::CheckTransport(id) => writeln!(err, "check transport failed for job {id}, reconcile job-log before retrying"),
        Failure::CheckEnded(id) => writeln!(err, "the forge ended job {id}, so its check was stopped"),
        Failure::CheckUnknown(id) => writeln!(err, "the forge does not know job {id} for this builder, reconcile job-log before acknowledging it"),
        Failure::CheckDelivered(id, e) => writeln!(err, "result committed for job {id} but receipt delivery failed ({e}), inspect job-log"),
        Failure::Prepared(e) => writeln!(err, "candidate committed but status delivery failed ({e}), inspect candidate-log"),
        Failure::Committed(e) => writeln!(err, "branch committed but status delivery failed ({e}), check ref-log and show-ref"),
        Failure::Usage => writeln!(err, "usage: td-forge upload-pack FILE|DIR | serve-backup DB RUN REPO | verify-bundle FILE | import-bundle FILE DIR | cat-object DIR ID | cat-path REPO REF EXPECTED PATH | cat-paths REPO REF EXPECTED PATH... | cat-blobs REPO REF EXPECTED ID... | diff-paths REPO REF EXPECTED BASE | diff-commit REPO REF EXPECTED COMMIT | diff-series REPO REF EXPECTED BASE | landing-trees|landing-diff|landing-diff-series REPO BRANCH REV:TIP TARGET AGAINST THROUGH | landing-series REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER | landing-bundle REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER CANDIDATE | review-base REPO BRANCH EXPECTED TARGET AGAINST | review-overlap REPO BRANCH EXPECTED TARGET AGAINST | series REPO REF EXPECTED BASE | init REPO sha1|sha256 | update-refs REPO REF OLD BUNDLE [REF OLD BUNDLE ...] | fork-ref REPO SOURCE EXPECTED BRANCH | fsck REPO REF EXPECTED | show-ref REPO | ref-log REPO | issues REPO [AREA] | issues-closed REPO | issue REPO NUMBER | issue-new REPO AREA | issue-edit REPO NUMBER VERSION AREA | issue-priority REPO NUMBER VERSION now|next|later|unsorted | issue-close REPO NUMBER VERSION | issue-reopen REPO NUMBER VERSION | issue-claim REPO NUMBER BRANCH | issue-release REPO NUMBER [BRANCH] | issue-areas REPO | issue-area REPO add|remove NAME | close-landed REPO | inbox REPO | prepare-queue REPO IDENTITY | prepare-live REPO IDENTITY SUITE SECONDS | claim-check REPO SUITE | check-report REPO JOB | serve-ready REPO NAME IDENTITY SUITE [TICKET JOB running|fail|canceled] | worker setup|setup-new SLOTS SUITE CHECKOUT MAIN_URL DEST [--kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...] | worker refresh TOKEN SUITE CHECKOUT MAIN_URL DEST | worker enable | worker enable SLOTS SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...] | worker serve|status|summary|diagnostics|settings|disable | worker acknowledge SLOT JOB [TOKEN] | work-ready SUITE one|live|daemon BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...] | serve-builder REPO NAME IDENTITY SUITE | builder-status REPO | job-builder REPO JOB | builders REPO | builder-log REPO NAME [AFTER] | set-builder REPO NAME PREVIOUS PRIORITY CAPACITY | serve-check REPO IDENTITY SUITE | ready-runner SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] | work-checks SUITE live -- RUNNER [ARG ...] --connect TRANSPORT [ARG ...] | work-checks SUITE once|SECONDS [--pause-file PATH] [--when PROBE] -- RUNNER [ARG ...] --connect TRANSPORT [ARG ...] | check-queue REPO IDENTITY SUITE once|SECONDS -- PROGRAM [ARG ...] | run-check REPO SUITE [TICKET JOB running|fail|canceled] -- PROGRAM [ARG ...] | retry-check REPO SUITE TICKET JOB running|fail|canceled | free-checks REPO | complete-check REPO JOB pass|fail EVIDENCE | job-log REPO BRANCH REV:TIP CONTEXT | queue REPO | review-scgi REPO HOST ACTOR RUN [--passkeys DIR [--appliance-keys]] | register-passkey RUN CODE | revoke-passkeys RUN | pair-review RUN CODE | revoke-review RUN | reviews REPO BRANCH | review-request REPO BRANCH | review-auto REPO | set-review-auto REPO PREVIOUS on|off | reviewer check DIR | reviewer serve [DIR [once]] | review-cgi REPO HOST ACTOR | comment REPO TICKET PREVIOUS STEP FILE old|new LINE | feedback REPO TICKET | request-changes REPO TICKET COUNT | review-audit REPO TICKET | submission-log REPO BRANCH | publish-live REPO NAME SECONDS -- PROGRAM [ARG ...] | publish-queue REPO NAME -- PROGRAM [ARG ...] | publish|publish-through REPO NAME TICKET RESULT PREVIOUS -- PROGRAM [ARG ...] | add-mirror REPO NAME TICKET RESULT OLD -- PROGRAM [ARG ...] | mirrors REPO [AFTER] | mirror-status REPO NAME | resume-mirror REPO NAME TOKEN -- PROGRAM [ARG ...] | mirror-log REPO NAME [AFTER] | landed-bundle REPO TICKET RESULT | landing-log REPO [AFTER] | landing-policy REPO | land-when-ready REPO TICKET RESULT | cancel-landing REPO APPROVAL | hold-landing REPO APPROVAL | release-landing REPO APPROVAL [TICKET] | front-landing REPO APPROVAL | standing-approvals REPO | pause-landing REPO | resume-landing REPO | land-ready REPO | land REPO TICKET RESULT | approve|land|land-when-ready REPO NAME[:TIP]... | land-when-ready REPO --all | override-checks REPO NAME[:TIP] REASON... | land-now REPO NAME[:TIP]... -- REASON... | candidate-bundle|candidate-diff|candidate-diff-series|candidate-series REPO TICKET | approve REPO TICKET RESULT ATTEMPT EVIDENCE [RECORD_ATTEMPT RECORD_EVIDENCE] | approve REPO TICKET RESULT 0 - | override-checks REPO TICKET RESULT REASON... | set-main REPO BRANCH EXPECTED REASON... | main-size REPO | repack-main REPO | candidate-status REPO TICKET | prepare REPO BRANCH REV:TIP AGAINST THROUGH COMMITTER PREVIOUS | candidate-log REPO BRANCH REV:TIP | main-policy REPO | protect-main REPO EXPECTED PREVIOUS branch|candidate|split SUITE | start-check REPO BRANCH REV:TIP CONTEXT PREVIOUS | finish-check REPO BRANCH REV:TIP CONTEXT ATTEMPT pass|fail EVIDENCE | check-status REPO BRANCH REV:TIP CONTEXT | check-log REPO BRANCH REV:TIP CONTEXT | triage REPO CONTEXT | mark-review REPO BRANCH REV:TIP PREVIOUS pending|deferred|changes|rejected | review-log REPO BRANCH REV:TIP | upload-ref REF REPO | receive-pack REF REPO | set-agent REPO NAME PREVIOUS BRANCH|PREFIX/ off|write|trusted-sha1 | agents REPO | agent-pushes REPO [AFTER] | assign-task REPO NAME GRANT START BUILDER WORKSPACE SESSION | task REPO NAME VERSION | ssh REPO PROJECT NAME | ssh-reviewer REPO PROJECT NAME | add-key REPO ROLE... KEY [LABEL] | remove-key REPO KEY|SHA256:FINGERPRINT | list-keys REPO | sync-keys REPO FILE"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::BufWriter;

    const HEADER: &[u8] =
        b"# v2 git bundle\n0123456789012345678901234567890123456789 refs/heads/main\n\n";
    const PACK: &[u8] = b"PACK\0\0\0\x02\0\0\0\x01opaque pack data plus trailer";
    const WANT: &[u8] = b"003cwant 0123456789012345678901234567890123456789 ofs-delta\n0000";

    #[test]
    fn reject_a_growing_bundle() {
        let admission = Alloc::UNLIMITED;
        let data = [HEADER, PACK, b"extra"].concat();
        let mut buf = [0; 512];
        let size = (HEADER.len() + PACK.len()) as u64;
        assert!(matches!(
            bundle(&admission, data.as_slice(), size, &mut buf),
            Err(Failure::Io(e)) if e.kind() == io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn reject_pipe_before_reading() {
        use std::os::fd::AsRawFd;
        let (read, _writer) = io::pipe().unwrap();
        let name = format!("/proc/self/fd/{}", read.as_raw_fd());
        let path = Path::new(&name);
        assert_eq!(
            open_input(path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            directory(path).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
    }

    #[test]
    fn verifier_checks_size_before_allocating_and_propagates_refusal() {
        let admission = Alloc::new(0);
        let mut output = Vec::new();
        for (size, error) in [
            (
                pack::MAX_SNAPSHOT + 1,
                pack::Error::Exceeds(pack::Bound::Snapshot),
            ),
            (PACK.len(), pack::Error::Allocation),
        ] {
            let result = verify(
                &admission,
                HEADER,
                (HEADER.len() + size) as u64,
                &mut output,
            );
            assert!(matches!(result, Err(Failure::Pack(e)) if e == error));
            assert!(output.is_empty());
        }
    }

    #[test]
    fn discovery_and_negotiation() {
        let data = [HEADER, PACK].concat();
        let mut out = Vec::new();
        serve(data.as_slice(), data.len() as u64, &b"0000"[..], &mut out).unwrap();
        assert!(out.ends_with(b"refs/heads/main\n0000"));
        let discovery = out.len();
        out.clear();
        let request = [
            WANT,
            b"0032have 1111111111111111111111111111111111111111\n00000009done\n",
        ]
        .concat();
        serve(
            data.as_slice(),
            data.len() as u64,
            request.as_slice(),
            &mut out,
        )
        .unwrap();
        assert_eq!(
            out.get(discovery..).unwrap(),
            [b"0008NAK\n0008NAK\n".as_slice(), PACK].concat()
        );
    }

    #[test]
    fn rejects_bad_pack_framing_before_advertisement() {
        for pack in [
            b"oops\0\0\0\x02\0\0\0\x01",
            b"PACK\0\0\0\x04\0\0\0\x01",
            b"PACK\0\0\0\x02\0\0\0\0",
        ] {
            let data = [HEADER, pack, PACK].concat();
            let mut out = Vec::new();
            assert!(serve(data.as_slice(), data.len() as u64, io::empty(), &mut out).is_err());
            assert!(out.is_empty());
        }
        assert!(serve(io::repeat(b'x'), 1000, io::empty(), io::sink()).is_err());
    }

    #[test]
    fn detects_incomplete_request_or_snapshot() {
        let data = [HEADER, PACK].concat();
        for request in [b"000".as_slice(), b"0007ab", b"0001", b"ffff", WANT] {
            let mut out = Vec::new();
            assert!(serve(data.as_slice(), data.len() as u64, request, &mut out).is_err());
            assert!(out.ends_with(b"0000"));
        }
        let request = [WANT, b"0009done\n"].concat();
        let err = serve(
            data.as_slice(),
            data.len() as u64 + 1,
            request.as_slice(),
            io::sink(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn lost_reply_stops_before_next_packet() {
        let data = [HEADER, PACK].concat();
        let request = [WANT, b"00000009done\n"].concat();
        let mut input = request.as_slice();
        let mut advertisement = Vec::new();
        serve(
            data.as_slice(),
            data.len() as u64,
            b"0000".as_slice(),
            &mut advertisement,
        )
        .unwrap();
        let mut space = vec![0; advertisement.len()];
        let err = serve(
            data.as_slice(),
            data.len() as u64,
            &mut input,
            BufWriter::new(space.as_mut_slice()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert_eq!(input, b"0009done\n");
    }
}
