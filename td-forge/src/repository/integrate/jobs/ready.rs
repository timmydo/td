//! Optional td policy adapter. Git, build tools and caches stay on the worker.
use super::*;
mod clean;
mod clones;
mod failures;
mod kvm;
mod landed;
mod log;
mod manifest;
pub(in crate::repository::integrate) use clean::{Finding, Verdict, LIMIT as FINDING_LIMIT};
pub(super) use clones::keep_clear;
#[cfg(test)]
pub(in crate::repository::integrate) use clones::Folder;
pub(in crate::repository::integrate) use clones::{hear, largest, Largest};
#[cfg(test)]
pub(in crate::repository::integrate) use manifest::counted;
pub(in crate::repository::integrate) use manifest::{
    entries as manifest_entries, failed as failed_steps, omitted as manifest_omitted,
    totals as manifest_totals, work, Entry as ManifestEntry, Failed,
};
mod passes;
mod pins;
mod progress;
pub(in crate::repository::integrate) use failures::{HEADING as FAILED_TESTS, MORE as MORE_TESTS};
pub(super) use kvm::limit as monitor_limit;
pub(super) use kvm::size as guest_size;
pub(crate) use kvm::{guest, init};
pub(super) use kvm::{room_beside, MEMORY_FLOOR_MIB};
#[cfg(test)]
pub(in crate::repository::integrate) use log::LOG_PAGE_BYTES;
pub(in crate::repository::integrate) use log::{
    expire_logs, read_log, LogPage, LOG_HEAD_BYTES, LOG_TAIL_BYTES,
};
mod record;
mod sandbox;
mod space;
pub(in crate::repository::integrate) use space::disk;
pub(super) use space::gib;
mod tool;
mod transfer;
pub(in crate::repository::integrate) use record::Record;
use record::Request;
pub(crate) use sandbox::child;
pub(super) use transfer::Transfer;
pub(in crate::repository::integrate) use transfer::{load_report, read_report, report_digest};

pub(super) struct Config {
    sync: bool,
    builder: OsString,
    objects: OsString,
    sources: OsString,
    tools: OsString,
    scratch: OsString,
    cache: Option<OsString>,
    kvm: Option<(OsString, kvm::Size)>,
    guest_slot: Option<u8>,
    /// Of the small slot, which keeps no disk and builds nothing.
    light: bool,
    reports: File,
    suite: [u8; 32],
}

/// What a running check shows its worker, and what it asks it.
struct Relay<'a> {
    progress: &'a mut dyn FnMut(&[u8]),
    /// Whether the forge has ended this job, so its guest can stop.
    ended: &'a mut dyn FnMut() -> bool,
    /// How many steps failed that an earlier check had passed.
    contradicted: u64,
}

struct Inputs<'a> {
    builder: &'a Path,
    objects: &'a Path,
    sources: &'a Path,
    tools: &'a Path,
    cache: Option<&'a Path>,
    /// The passes of earlier checks to put in the checkout.
    passes: Option<&'a Path>,
    /// What the worker says of the pinned files, for the output.
    notes: &'a [u8],
    /// The main commit the builder was built from, when the worker built it.
    main: Option<Id>,
}

impl Config {
    fn inputs<'a>(&'a self, (builder, main): (&'a Path, Option<Id>)) -> Inputs<'a> {
        Inputs {
            builder,
            objects: Path::new(&self.objects),
            sources: Path::new(&self.sources),
            tools: Path::new(&self.tools),
            cache: self.cache.as_deref().map(Path::new),
            passes: None,
            notes: &[],
            main,
        }
    }

    /// The check tool for `job`, whose base the mirror's main must already
    /// hold: only main's own history may supply one. A directory in place
    /// of a program holds those this worker builds.
    fn tool<'a>(
        &'a self,
        job: &Request<'_>,
        buf: &'a mut [u8; 4096],
    ) -> Result<(&'a Path, Option<Id>), Failure> {
        let path = Path::new(&self.builder);
        if !path.is_dir() {
            return Ok((path, None));
        }
        let bench = tool::Bench {
            root: path,
            mirror: self.mirror()?,
            rust: Path::new(&self.tools),
        };
        let (path, id) = bench.tool(job.format, job.against, buf)?;
        Ok((path, Some(id)))
    }

    pub(super) fn check_tools(&self) -> Result<(), Failure> {
        let builder = Path::new(&self.builder);
        if !builder.is_dir() {
            managed::executable(builder)?;
        }
        for name in ["bin/rustc", "bin/cargo"] {
            managed::executable(child_path(Path::new(&self.tools), name, &mut [0; 4096])?)?;
        }
        td_fs::check_private_dir(Path::new(&self.scratch))?;
        let guest: &[&str] = if self.kvm.is_some() {
            &["curl", "stat", "sync"]
        } else {
            &[]
        };
        for name in ["cp", "git"].iter().chain(guest) {
            td_fs::executable_on_path(name).ok_or(io::Error::from(io::ErrorKind::NotFound))?;
        }
        Ok(())
    }

    fn mirror(&self) -> Result<&Path, Failure> {
        let path = Path::new(&self.objects);
        if path.file_name() != Some(std::ffi::OsStr::new("objects")) {
            return Err(Failure::Usage);
        }
        path.parent().ok_or(Failure::Usage)
    }

    fn git(&self, args: &[&str]) -> Result<bool, Failure> {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("git");
        cmd.current_dir(self.mirror()?)
            .env_clear()
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--git-dir=.", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in ["PATH", "HOME", "SSH_AUTH_SOCK"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        Ok(cmd.status()?.success())
    }

    pub(super) fn enable_sync(&mut self) -> Result<(), Failure> {
        if !self.git(&["config", "--local", "--get", "core.bare", "^true$"])?
            || !self.git(&["remote", "get-url", "origin"])?
        {
            return Err(Failure::Usage);
        }
        match std::fs::symlink_metadata(child_path(
            Path::new(&self.objects),
            "info/alternates",
            &mut [0; 4096],
        )?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(Failure::Usage),
        }
        self.sync = true;
        Ok(())
    }

    fn sync_base(&self, against: &str) -> Result<(), Failure> {
        let includes = || self.git(&["merge-base", "--is-ancestor", against, "refs/heads/main"]);
        // Serialize refreshes across slots without holding the lock during a
        // build; unlocked before the close, as sibling slots spawn children.
        let lock = directory(self.mirror()?)?;
        lock.lock()?;
        let _lock = td_fs::HeldLock::new(lock);
        if !includes()? && (!self.fetch_main()? || !includes()?) {
            return Err(io::Error::other("worker main unavailable").into());
        }
        Ok(())
    }

    /// Brings the mirror's main to the forge's, under the mirror's lock.
    fn fetch_main(&self) -> Result<bool, Failure> {
        self.git(&[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--no-prune",
            "--no-write-commit-graph",
            "origin",
            "refs/heads/main:refs/heads/main",
        ])
    }

    pub(super) fn parse(
        suite: &std::ffi::OsStr,
        mut args: impl Iterator<Item = OsString>,
        mode: managed::Mode,
    ) -> Result<Self, Failure> {
        let (
            Some(builder),
            Some(objects),
            Some(sources),
            Some(tools),
            Some(scratch),
            Some(reports),
            option,
        ) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        )
        else {
            return Err(Failure::Usage);
        };
        for path in [&builder, &objects, &sources, &tools, &scratch, &reports] {
            if !Path::new(path).is_absolute() || arg(path)?.len() > 1024 {
                return Err(Failure::Usage);
            }
        }
        let (cache, kvm) = if let Some(flag) = option {
            let path = args.next().ok_or(Failure::Usage)?;
            let memory = match args.next() {
                Some(word) if flag == "--kvm" && word == "--vm-memory-mib" => {
                    Some(args.next().ok_or(Failure::Usage)?)
                }
                Some(_) => return Err(Failure::Usage),
                None => None,
            };
            if args.next().is_some() || !Path::new(&path).is_absolute() || arg(&path)?.len() > 1024
            {
                return Err(Failure::Usage);
            }
            if flag == "--kvm" {
                // A managed profile stores its slot's share; a lone runner
                // takes the whole default.
                let memory = memory.as_deref().map(arg).transpose()?;
                let size = kvm::size(Path::new(&path), 1, memory)?;
                (None, Some((path, size)))
            } else if flag == "--build-cache" {
                sandbox::mount_cache(Path::new(&path), |_, _| {})?;
                (Some(path), None)
            } else {
                return Err(Failure::Usage);
            }
        } else {
            (None, None)
        };
        let suite = checks::digest(arg(suite)?)?;
        for dir in [&objects, &sources, &tools] {
            if kvm.is_some() {
                kvm::input_dir(Path::new(dir))?;
            } else {
                directory(Path::new(dir))?;
            }
        }
        directory(Path::new(&scratch))?;
        if !matches!(mode, managed::Mode::Manual) {
            td_fs::check_private_dir(Path::new(&reports))?;
        }
        sandbox::vendor_present(Path::new(&sources))?;
        // Check the backing directory even when configured via a symlink.
        let scratch = std::fs::canonicalize(scratch)?;
        if scratch.as_os_str().len() > 1024
            || scratch.starts_with("/tmp")
            || scratch
                .to_str()
                .is_none_or(|s| s.contains([':', '\n', '\r']))
        {
            return Err(Failure::Usage);
        }
        if let Some((kit, _)) = &kvm {
            kvm::check_storage(&scratch, [kit, &objects, &sources, &tools].map(Path::new))?;
        }
        let bench = Path::new(&builder).is_dir();
        if bench {
            tool::check_bench(Path::new(&builder), &scratch)?;
        }
        let mut config = Self {
            sync: false,
            builder,
            objects,
            sources,
            tools,
            scratch: scratch.into_os_string(),
            cache,
            guest_slot: mode.slot().filter(|_| kvm.is_some()),
            light: mode.light(),
            kvm,
            reports: directory(Path::new(&reports))?,
            suite,
        };
        if bench {
            config.enable_sync()?;
        }
        Ok(config)
    }
}

pub(in crate::repository::integrate) fn child_path<'a>(
    dir: &Path,
    name: &str,
    buf: &'a mut [u8; 4096],
) -> io::Result<&'a Path> {
    Ok(Path::new(
        format_into(
            buf,
            format_args!("{}/{name}", dir.to_str().ok_or_else(invalid)?),
        )
        .map_err(|_| invalid())?,
    ))
}

fn drain(
    mut input: impl Read,
    hash: &mut Sha256,
    mut visit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let mut buf = [0; 16384];
    let mut len = 0u64;
    loop {
        let count = match input.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if count == 0 {
            return Ok(len);
        }
        let part = buf.get(..count).ok_or_else(invalid)?;
        len = len.checked_add(count as u64).ok_or_else(invalid)?;
        hash.update(part);
        visit(part)?;
    }
}

fn receive(
    job: &Request<'_>,
    dir: &Path,
    mut input: impl Read,
    expected: Option<u64>,
) -> Result<[u8; 32], Failure> {
    let mut buf = [0; 512];
    let id = |s: &str| Id::from_hex(job.format, s).ok_or_else(invalid);
    let header =
        td_git::pack::candidate_header(&mut buf, job.format, id(job.against)?, id(job.result)?)?;
    let mut raw = [0; 512];
    let received = raw.get_mut(..header.len()).ok_or_else(invalid)?;
    input.read_exact(received)?;
    if received != header.as_bytes() {
        return Err(invalid().into());
    }
    let mut hash = Sha256::new();
    let mut file = File::create_new(child_path(dir, "candidate.bundle", &mut [0; 4096])?)?;
    file.write_all(received)?;
    hash.update(received);
    let length = drain(
        input.take(td_git::pack::MAX_PACK as u64 + 1),
        &mut hash,
        |part| file.write_all(part),
    )?;
    if !(1..=td_git::pack::MAX_PACK as u64).contains(&length)
        || expected.is_some_and(|size| size != length + header.len() as u64)
    {
        return Err(invalid().into());
    }
    file.flush()?;
    Ok(hash.finalize())
}

fn execute(
    admission: &impl Reservations,
    config: &Config,
    job: &Request<'_>,
    input: impl Read,
    size: Option<u64>,
    prior: Option<&[u8]>,
    relay: &mut Relay<'_>,
) -> Result<bridge::Report, Failure> {
    if job.suite != config.suite {
        return Err(refs::Error::Stale.into());
    }
    if let Some((attempt, digest)) = job.prior {
        let local;
        let data = if let Some(bytes) = prior {
            if Sha256::digest(bytes) != digest {
                return Err(invalid().into());
            }
            bytes
        } else {
            local = reports::load(admission, &config.reports, &digest, record::LIMIT)?;
            &local
        };
        if !Record::parse(data)?.covers(job, attempt) {
            return Err(refs::Error::Stale.into());
        }
        if prior.is_some() {
            reports::retain(admission, &config.reports, data)?;
        }
    }
    // A slot's own record of its guest is for the forge's jobs.
    let slot = config.guest_slot.filter(|_| !job.clean());
    let scratch = match job.clean() {
        true => td_fs::TempDir::new_in(Path::new(&config.scratch), clean::TAG)?,
        false => managed::guests::scratch(Path::new(&config.scratch), slot, job.id)?,
    };
    let bundle = receive(job, scratch.path(), input, size)?;
    if config.sync {
        config.sync_base(job.against)?;
    }
    // After the bundle: the forge watches for a cancellation only then.
    let mut tool = [0; 4096];
    let tool = config.tool(job, &mut tool)?;
    let mut hash = Sha256::new();
    let (file, _) = td_fs::open_real_file(tool.0, "builder")?;
    drain(file, &mut hash, |_| Ok(()))?;
    let builder = hash.finalize();
    let asked = record::Asked {
        job,
        builder,
        bundle,
    };
    let report = if let Some((dir, guest)) = &config.kvm {
        kvm::check(
            admission,
            config,
            tool,
            scratch.path(),
            &asked,
            (Path::new(dir), *guest),
            relay,
        )?
    } else {
        let run = sandbox::check_until(
            admission,
            config.inputs(tool),
            scratch.path(),
            job,
            relay.progress,
            relay.ended,
        )?;
        record::encode(admission, job, builder, bundle, &run)?
    };
    scratch.cleanup()?;
    if let Some(slot) = slot {
        managed::guests::retire(slot, Path::new(&config.scratch))?;
    }
    let report_fields = asked.answer(&report)?;
    manifest::log(report_fields.manifest);
    let evidence = reports::retain(admission, &config.reports, &report)?;
    Ok(bridge::Report {
        verdict: report_fields.verdict,
        evidence,
    })
}

pub(crate) fn runner(
    admission: &impl Reservations,
    suite: &std::ffi::OsStr,
    args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let config = Config::parse(suite, args, managed::Mode::Manual)?;
    let mut input = io::stdin().lock();
    let mut buf = [0; pull::HEADER];
    for n in 0..buf.len() {
        let byte = buf.get_mut(n).ok_or_else(invalid)?;
        input.read_exact(std::slice::from_mut(byte))?;
        if *byte == b'\n' {
            let line =
                std::str::from_utf8(buf.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
            let job = Request::parse(line)?;
            let relay = &mut Relay {
                progress: &mut |_| {},
                ended: &mut || false,
                contradicted: 0,
            };
            return Ok(
                execute(admission, &config, &job, input, None, None, relay)?.send(job.id, out)?
            );
        }
    }
    Err(invalid().into())
}
