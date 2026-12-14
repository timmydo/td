//! The td-db jobs (td-mta/PRODUCTION.md, "td-db measurements"): the
//! tools the build account builds from the live release's revision, and
//! the bench on this host's disks. No job here fences, stops or changes
//! a service; each keeps the live release.
use super::*;
use crate::common::{child_in, digest_in, fmt_in, free_bytes_in, owned_in, private_dir_in, set_in};
use crate::physical::{stop_unit, GIB, JOB_SCRATCH, RUN_SCRATCH, SCRATCH, VOLUME};
use crate::target::owned_path;
use crate::tddb;
use std::ffi::OsStr;

#[path = "activation_tddb_rehearsal.rs"]
mod rehearsal;

/// The most of a tool's output the controller reads back.
const LOG_LIMIT: u64 = 4 << 20;
/// The empty store the server measures its memory on.
const MEMORY_STORE: &str = "256M";

/// Transient units that run the tools as td-mta: no network, the system
/// read-only, the operator's and the mail state's directories hidden,
/// and only `binds` writable, each file held to the step's limit. Each
/// stops with the job's own unit, possibly after the controller exits.
pub(super) struct Sandbox<'h> {
    host: &'h Host,
    work: PathBuf,
    job: String,
    tag: String,
    binds: Vec<(PathBuf, PathBuf)>,
}

impl<'h> Sandbox<'h> {
    pub(super) fn new(d: &Deployment<'h>, binds: Vec<(PathBuf, PathBuf)>) -> R<Self> {
        let admission = d.host.admission();
        let job = name(&d.work)?;
        let token = job.strip_prefix("deploy-").ok_or("operator workspace")?;
        Ok(Self {
            host: d.host,
            job: owned_in(admission, job)?,
            tag: fmt_in(admission, format_args!("td-mta-tddb-{token}"))?,
            work: owned_path(admission, &d.work)?,
            binds,
        })
    }

    fn unit(&self, step: &str) -> R<String> {
        fmt_in(self.host.admission(), format_args!("{}-{step}", self.tag))
    }

    fn command(&self, unit: &str, wait: bool, limit: u64, extra: &[String]) -> R<Command> {
        let admission = self.host.admission();
        let mut cmd = self.host.cmd("systemd-run");
        cmd.args(["--quiet", "--collect"]);
        if wait {
            cmd.args(["--wait", "--pipe"]);
        }
        cmd.arg(fmt_in(admission, format_args!("--unit={unit}"))?)
            .arg("--property=Type=exec");
        for property in [
            fmt_in(
                admission,
                format_args!("BindsTo=td-mta-{}.service", self.job),
            )?,
            fmt_in(admission, format_args!("After=td-mta-{}.service", self.job))?,
            fmt_in(admission, format_args!("LimitFSIZE={limit}"))?,
        ] {
            cmd.arg(fmt_in(admission, format_args!("--property={property}"))?);
        }
        for property in extra {
            cmd.arg(fmt_in(admission, format_args!("--property={property}"))?);
        }
        for (source, target) in &self.binds {
            cmd.arg(fmt_in(
                admission,
                format_args!(
                    "--property=BindPaths={}:{}",
                    unit_path(source)?,
                    unit_path(target)?
                ),
            )?)
            .arg(fmt_in(
                admission,
                format_args!("--property=ReadWritePaths={}", unit_path(target)?),
            )?);
        }
        cmd.args([
            "--property=User=td-mta",
            "--property=Group=td-mta",
            "--property=PrivateNetwork=yes",
            "--property=PrivateTmp=yes",
            "--property=PrivateIPC=yes",
            "--property=PrivateDevices=yes",
            "--property=NoNewPrivileges=yes",
            "--property=ProtectSystem=strict",
            "--property=ProtectHome=yes",
            "--property=UMask=0077",
            "--property=KillSignal=SIGINT",
            "--property=TimeoutStopSec=45",
            "--property=InaccessiblePaths=/var/lib/td-mta /var/lib/td-mta-operator /data",
            "--",
        ]);
        Ok(cmd)
    }

    fn log_path(&self, step: &str) -> R<PathBuf> {
        let admission = self.host.admission();
        child_in(
            admission,
            &self.work,
            &fmt_in(admission, format_args!("tddb-{step}.log"))?,
        )
    }

    /// `step`'s failure, `error`, with the last line its log holds; the
    /// unit is stopped before the log is read, so its last words are in.
    fn failed(&self, step: &str, unit: &str, error: &dyn std::fmt::Display) -> R<()> {
        let stopped = stop_unit(self.host, unit);
        let text = self
            .log_path(step)
            .and_then(|path| log_text(self.host, &path));
        let last = match &text {
            Ok(text) => last_line(text),
            Err(_) => "its log is unreadable",
        };
        let failed = match fmt_in(
            self.host.admission(),
            format_args!("td-db step {step} failed ({error}; tddb-{step}.log): {last}"),
        ) {
            Ok(message) => message.into(),
            Err(error) => error,
        };
        after_recovery(
            self.host.admission(),
            Err(failed),
            stopped,
            "stopping its unit",
        )
    }

    /// `program` run to its end as step `step`, its output kept in the
    /// job's `tddb-STEP.log` and returned; a failure names the log's
    /// last line.
    pub(super) fn run(
        &self,
        step: &str,
        program: &Path,
        args: &[&OsStr],
        limit: u64,
        timeout: Duration,
    ) -> R<String> {
        let unit = self.unit(step)?;
        let log_path = self.log_path(step)?;
        let log = create_file(&log_path, 0o600)?;
        let mut cmd = self.command(&unit, true, limit, &[])?;
        cmd.arg(program).args(args);
        if let Err(error) = self.host.run_to(&mut cmd, timeout, &log, Some(&log)) {
            return self.failed(step, &unit, &error).map(|()| String::new());
        }
        log_text(self.host, &log_path)
    }

    /// `program` started as step `step`'s service, which runs until
    /// stopped, its output appended to the job's `tddb-STEP.log`. A
    /// start that fails stops whatever systemd may have started.
    fn start(&self, step: &str, program: &Path, args: &[&OsStr], limit: u64) -> R<String> {
        let admission = self.host.admission();
        let unit = self.unit(step)?;
        let log_path = self.log_path(step)?;
        drop(create_file(&log_path, 0o600)?);
        let mut extra = Vec::new();
        for stream in ["StandardOutput", "StandardError"] {
            let property = fmt_in(
                admission,
                format_args!("{stream}=append:{}", unit_path(&log_path)?),
            )?;
            td_alloc::push_in(admission, &mut extra, property)?;
        }
        let mut cmd = self.command(&unit, false, limit, &extra)?;
        cmd.arg(program).args(args);
        if let Err(error) = self.host.run(&mut cmd) {
            return self.failed(step, &unit, &error).map(|()| unit);
        }
        Ok(unit)
    }
}

/// Whether a unit in `state` (its ActiveState) is still starting or up.
pub(super) fn running(state: &str) -> bool {
    matches!(state, "active" | "activating")
}

/// Stale tool and scratch PostgreSQL services in plain systemctl list-units output.
pub(super) fn tddb_units(admission: &td_alloc::Alloc, listing: &str) -> R<Vec<String>> {
    let mut units = Vec::new();
    for line in listing.lines() {
        let Some(unit) = line.split_ascii_whitespace().next() else {
            continue;
        };
        let Some(base) = unit.strip_suffix(".service") else {
            continue;
        };
        let scratch = base
            .strip_prefix("td-mta-trial-td_cut_")
            .and_then(|b| b.strip_suffix(crate::tddb::rehearsal::SCRATCH_PGDATA))
            .and_then(|b| b.strip_suffix('-'))
            .is_some_and(|b| b.len() == 32 && b.bytes().all(|c| c.is_ascii_hexdigit()));
        let tool = base
            .strip_prefix("td-mta-tddb-")
            .and_then(|tail| tail.split_once('-'))
            .is_some_and(|(token, step)| {
                numbered_name(token, "")
                    && !step.is_empty()
                    && step.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            });
        if scratch || tool {
            td_alloc::push_in(admission, &mut units, owned_in(admission, unit)?)?;
        }
    }
    Ok(units)
}

/// Whether nothing is at `path`, a link included: only NotFound says so.
pub(super) fn absent(path: &Path) -> R<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// `unit`'s ActiveState.
fn unit_state(host: &Host, unit: &str) -> R<String> {
    host.out(
        host.cmd("systemctl")
            .arg("show")
            .arg(unit)
            .args(["-p", "ActiveState", "--value"]),
    )
}

/// A tool's whole log, bounded, as text.
fn log_text(host: &Host, path: &Path) -> R<String> {
    let bytes = match read_bytes(host.admission(), File::open(path)?, LOG_LIMIT) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Err(fmt_in(
                host.admission(),
                format_args!("reading a td-db tool's log: {e}"),
            )?
            .into())
        }
    };
    Ok(String::from_utf8(bytes).map_err(|_| "a td-db tool's output is not UTF-8 text")?)
}

/// The last non-blank line of `text`.
pub(super) fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
}

/// A pathname systemd's path properties carry intact.
fn unit_path(path: &Path) -> R<&str> {
    let text = path.to_str().ok_or("non-UTF8 td-db path")?;
    require(
        text.starts_with('/')
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b)),
        "invalid td-db path",
    )?;
    Ok(text)
}

/// A directory td-mta owns alone, for the tools to write.
fn service_dir(host: &Host, path: &Path) -> R<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    host.run(host.cmd("chown").arg("td-mta:td-mta").arg(path))
}

fn remove_tree(path: &Path) -> R<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

/// Whether `meta`, read without following a link, is a directory (or,
/// unless `dir`, a regular file) that `uid` owns and neither its group
/// nor others may write.
pub(super) fn trusted_node(meta: &fs::Metadata, uid: u32, dir: bool) -> bool {
    let kind = if dir { meta.is_dir() } else { meta.is_file() };
    kind && meta.uid() == uid && meta.mode() & 0o022 == 0
}

/// A `trusted_node` the tools' account reaches as one of the others: it
/// may search a directory or run an executable, and read the rest.
pub(super) fn shared_node(meta: &fs::Metadata, uid: u32, dir: bool, exec: bool) -> bool {
    let need = if dir || exec { 0o005 } else { 0o004 };
    trusted_node(meta, uid, dir) && meta.mode() & need == need
}

/// The directory at `path` made, or kept, as `uid`'s, 0755. mkdir masks
/// its mode with the controller's umask (0077), so the mode is set
/// after; an existing directory that is `uid`'s and no one else's to
/// write is repaired the same way, anything else refused.
pub(super) fn shared_dir(path: &Path, uid: u32) -> R<()> {
    match fs::DirBuilder::new().mode(0o755).create(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    let meta = fs::symlink_metadata(path)?;
    require(
        trusted_node(&meta, uid, true),
        "td-db tools directory ownership",
    )?;
    if meta.mode() & 0o7777 != 0o755 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// What the build account's `test -f` of the installer's source says:
/// exit 1 alone is a release without it.
pub(super) fn installer_present(code: Option<i32>) -> R<()> {
    match code {
        Some(0) => Ok(()),
        Some(1) => Err(
            "the live release predates the td-db tools: deploy a release that has them first"
                .into(),
        ),
        _ => Err("checking the live release for the td-db tools failed".into()),
    }
}

/// Whether the server's socket at `path` is up as `stats` admits it: a
/// socket of mode 0600, which the server sets after binding it.
pub(super) fn socket_ready(path: &Path) -> R<bool> {
    use std::os::unix::fs::FileTypeExt;
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_socket() && meta.mode() & 0o7777 == 0o600),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A process's resident and peak resident bytes from its procfs
/// `status`, which reports no size and so is read to its end.
pub(super) fn process_memory(admission: &td_alloc::Alloc, status: &Path) -> R<(u64, u64)> {
    let bytes = read_bytes(admission, File::open(status)?, 64 * 1024)?;
    let text = std::str::from_utf8(&bytes)?;
    Ok((
        tddb::status_bytes(text, "VmRSS").ok_or("server resident memory")?,
        tddb::status_bytes(text, "VmHWM").ok_or("server peak memory")?,
    ))
}

/// The tools releases in `dir` a new `keep` makes surplus: every other
/// release but the most recently installed, and any staging directory
/// an interrupted install left. Removed; their names returned.
pub(super) fn prune_tools(admission: &td_alloc::Alloc, dir: &Path, keep: &str) -> R<Vec<String>> {
    let mut releases = Vec::new();
    let mut removed = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry
            .file_name()
            .to_str()
            .map(|n| owned_in(admission, n))
            .transpose()?
        else {
            continue;
        };
        let meta = fs::symlink_metadata(entry.path())?;
        if name == keep || !meta.is_dir() {
            continue;
        }
        if name.starts_with("stage-") {
            remove_tree(&entry.path())?;
            td_alloc::push_in(admission, &mut removed, name)?;
        } else if name.starts_with(tddb::RELEASE_PREFIX) {
            let stamp = child_in(admission, &entry.path(), "deployment-inputs.json")?;
            let installed = match fs::symlink_metadata(&stamp) {
                Ok(stamp) => stamp.modified()?,
                Err(_) => meta.modified()?,
            };
            td_alloc::push_in(admission, &mut releases, (installed, name))?;
        }
    }
    let newest = releases.iter().map(|(at, _)| *at).max();
    let mut kept = false;
    for (at, name) in releases {
        if Some(at) == newest && !kept {
            kept = true;
            continue;
        }
        remove_tree(&child_in(admission, dir, &name)?)?;
        td_alloc::push_in(admission, &mut removed, name)?;
    }
    Ok(removed)
}

/// The mount point holding `path`, as `df` names it.
fn mount_of(host: &Host, path: &Path) -> R<String> {
    let text = host.out(
        host.cmd("df")
            .args(["-B1", "--output=target,avail", "--"])
            .arg(path),
    )?;
    Ok(crate::space::df_row(host.admission(), &text)?.0)
}

impl Deployment<'_> {
    /// BindsTo stops units asynchronously. Wait for them before
    /// removing the scratch of a killed job under the activation lock.
    pub(super) fn clear_scratch(&mut self) -> R<()> {
        let admission = self.host.admission();
        let trial = fmt_in(
            admission,
            format_args!(
                "td-mta-trial-*-{}.service",
                crate::tddb::rehearsal::SCRATCH_PGDATA
            ),
        )?;
        let listing = self.host.out(self.host.cmd("systemctl").args([
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "--type=service",
            "td-mta-tddb-*",
            &trial,
        ]))?;
        for unit in tddb_units(admission, &listing)? {
            stop_unit(self.host, &unit)?;
        }
        let own = name(&self.work)?;
        let removed =
            crate::physical::remove_scratch(admission, Path::new(VOLUME), Path::new(OP), |n| {
                n != own && numbered_name(n, "deploy-")
            })?;
        let run = crate::physical::remove_run_scratch(admission, Path::new("/run"))?;
        if removed.is_empty() && run.is_empty() {
            return Ok(());
        }
        let mut paths = Vec::new();
        for path in removed.iter().chain(&run) {
            let path = owned_in(admission, path.to_str().ok_or("scratch path")?)?;
            td_alloc::push_in(admission, &mut paths, Json::Str(path))?;
        }
        self.retain([("stale_tddb_scratch", Json::Arr(paths))])?;
        self.event("removed stale td-db scratch")?;
        Ok(())
    }

    fn tddb_preflight(&self) -> R<()> {
        require(
            !Path::new(FENCE).try_exists()?,
            "unfinished deployment fence: run td-mta/deploy --recover",
        )?;
        require(
            self.previous == self.candidate && fs::canonicalize(ACTIVE)? == self.previous,
            "the td-db jobs keep the live release",
        )
    }

    /// The tools of the live release's revision, under `TOOLS`: verified
    /// where a release of them is kept, else built by the build account
    /// as td-mta is and imported. Nothing enters /td/store.
    pub(super) fn tddb_tools(&mut self) -> R<PathBuf> {
        let admission = self.host.admission();
        let revision = owned_in(admission, field(&self.record, "revision")?)?;
        let tree = owned_in(admission, field(&self.record, "tree")?)?;
        let parent = Path::new(tddb::TOOLS);
        let dest = child_in(
            admission,
            parent,
            &fmt_in(
                admission,
                format_args!("{}{revision}", tddb::RELEASE_PREFIX),
            )?,
        )?;
        // Every job, so a directory an earlier job left 0700 is mended.
        shared_dir(parent, 0)?;
        let built = absent(&dest)?;
        let mut pruned = Vec::new();
        if built {
            self.event("building the td-db tools")?;
            self.in_checkout(&revision, |d, source, prefix| {
                d.tools_in(source, prefix, &tree, &revision, &dest)
            })?;
            for gone in prune_tools(admission, parent, name(&dest)?)? {
                td_alloc::push_in(admission, &mut pruned, Json::Str(gone))?;
            }
        }
        let mut record = self.tools_record(&dest, &revision, &tree, built)?;
        if built {
            set_in(admission, &mut record, "pruned", Json::Arr(pruned))?;
        }
        self.retain([("tddb_tools", record)])?;
        self.event(if built {
            "td-db tools built"
        } else {
            "td-db tools verified"
        })?;
        Ok(dest)
    }

    fn tools_in(
        &self,
        source: &Path,
        prefix: &Path,
        tree: &str,
        revision: &str,
        dest: &Path,
    ) -> R<()> {
        let admission = self.host.admission();
        require(
            self.host.out(
                self.build_command()
                    .args(["git", "-C"])
                    .arg(source)
                    .args(["rev-parse", "HEAD^{tree}"]),
            )? == tree,
            "remote checkout tree mismatch",
        )?;
        // As the build account, which owns the checkout.
        let present = self.host.exec(
            self.build_command().args(["test", "-f"]).arg(child_in(
                admission,
                source,
                "builder/src/install_mta_tddb.rs",
            )?),
            &[],
            Duration::from_secs(40),
            false,
        )?;
        installer_present(present.status.code())?;
        let log = create_file(&child_in(admission, &self.work, "tddb-build.log")?, 0o600)?;
        let installed = child_in(admission, prefix, "installed")?;
        self.host.run_to(
            self.build_command()
                .arg(child_in(admission, source, "install-td-mta")?)
                .arg("--td-db-tools")
                .arg("--prefix")
                .arg(&installed)
                .current_dir(source),
            Duration::from_secs(3600),
            &log,
            Some(&log),
        )?;
        let server = PathBuf::from(self.host.out(
            self.build_command().args(["readlink", "-e"]).arg(child_in(
                admission,
                &installed,
                "bin/td-db-server",
            )?),
        )?);
        // By its parts: a path spelling the td-db crate's directory reads
        // to affected-checks as a read of that crate.
        let lib = child_in(admission, &installed, "lib")?;
        let releases = child_in(admission, &child_in(admission, &lib, "td-db")?, "releases")?;
        require(
            server.starts_with(&releases) && name(&server)? == "td-db-server",
            "td-db tools release path",
        )?;
        let stage = td_fs::TempDir::new_in(parent(dest)?, "stage")?;
        self.import_files(parent(&server)?, stage.path(), tddb::EXECUTABLES)?;
        let mut sums = Json::Obj(Vec::new());
        for file in tddb::FILES {
            let path = child_in(admission, stage.path(), file)?;
            require(path.is_file(), "td-db tools release is incomplete")?;
            set_in(
                admission,
                &mut sums,
                file,
                Json::Str(digest_in(admission, &path)?),
            )?;
        }
        let mut stamp = Json::Obj(Vec::new());
        for (key, value) in [("revision", revision), ("tree", tree)] {
            set_in(
                admission,
                &mut stamp,
                key,
                Json::Str(owned_in(admission, value)?),
            )?;
        }
        set_in(admission, &mut stamp, "sha256", sums)?;
        durable(
            admission,
            &child_in(admission, stage.path(), "deployment-inputs.json")?,
            &stamp,
        )?;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755))?;
        fs::rename(stage.path(), dest)?;
        self.host
            .run(self.host.cmd("sync").arg("-f").arg(parent(dest)?))
    }

    /// A kept tools release, checked against its record: root's, of this
    /// revision and tree, each file hashing as built.
    fn tools_record(&self, dest: &Path, revision: &str, tree: &str, built: bool) -> R<Json> {
        let admission = self.host.admission();
        // Root's alone, and td-mta's to reach as one of the others.
        require(
            shared_node(&fs::symlink_metadata(parent(dest)?)?, 0, true, false)
                && shared_node(&fs::symlink_metadata(dest)?, 0, true, false),
            "td-db tools release ownership or mode",
        )?;
        // The record the hashes are checked against: root's like them.
        let stamp_path = child_in(admission, dest, "deployment-inputs.json")?;
        require(
            trusted_node(&fs::symlink_metadata(&stamp_path)?, 0, false),
            "td-db tools record ownership",
        )?;
        let stamp = read_json(admission, &stamp_path, 64 * 1024)?;
        require(
            field(&stamp, "revision")? == revision && field(&stamp, "tree")? == tree,
            "td-db tools release provenance",
        )?;
        let sums = stamp.get("sha256").ok_or("td-db tools release record")?;
        let mut record = Json::Obj(Vec::new());
        set_in(
            admission,
            &mut record,
            "revision",
            Json::Str(owned_in(admission, revision)?),
        )?;
        set_in(
            admission,
            &mut record,
            "dir",
            Json::Str(owned_in(admission, dest.to_str().ok_or("tools path")?)?),
        )?;
        set_in(admission, &mut record, "built", Json::Bool(built))?;
        for file in tddb::FILES {
            let path = child_in(admission, dest, file)?;
            require(
                shared_node(
                    &fs::symlink_metadata(&path)?,
                    0,
                    false,
                    tddb::EXECUTABLES.contains(file),
                ),
                "td-db tools file ownership or mode",
            )?;
            let hash = digest_in(admission, &path)?;
            require(
                sums.get(file).and_then(Json::as_str) == Some(hash.as_str()),
                "td-db tools file changed since it was built",
            )?;
            set_in(admission, &mut record, file, Json::Str(hash))?;
        }
        Ok(record)
    }

    /// The bench's commit cases on the job directory's filesystem and on
    /// the recovery volume, then the server's memory at the candidate
    /// configuration on an empty store of td-mta's schema.
    pub(super) fn tddb_bench(&mut self) -> R<()> {
        self.tddb_preflight()?;
        crate::physical::recovery_volume(self.host.admission())?;
        // Before the tools' build, which writes on the root too.
        self.free_space(space::Job::Bench, space::Sizes::default())?;
        let tools = self.tddb_tools()?;
        let admission = self.host.admission();
        let mut made = Vec::new();
        let result = (|| -> R<()> {
            let runtime = private_dir_in(admission, Path::new("/run"), RUN_SCRATCH)?;
            td_alloc::push_in(admission, &mut made, owned_path(admission, &runtime)?)?;
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o711))?;
            let local = child_in(admission, &self.work, JOB_SCRATCH)?;
            fs::DirBuilder::new().mode(0o700).create(&local)?;
            td_alloc::push_in(admission, &mut made, owned_path(admission, &local)?)?;
            self.host
                .run(self.host.cmd("chown").arg("td-mta:td-mta").arg(&local))?;
            let volume = private_dir_in(admission, Path::new(VOLUME), SCRATCH)?;
            td_alloc::push_in(admission, &mut made, owned_path(admission, &volume)?)?;
            self.host
                .run(self.host.cmd("chown").arg("td-mta:td-mta").arg(&volume))?;
            let mut binds = Vec::new();
            for (source, label) in [(&local, "local"), (&volume, "volume")] {
                // A mountpoint: the unit sees its source's mode over it.
                let target = child_in(admission, &runtime, label)?;
                fs::DirBuilder::new().mode(0o700).create(&target)?;
                td_alloc::push_in(
                    admission,
                    &mut binds,
                    (owned_path(admission, source)?, target),
                )?;
            }
            let sandbox = Sandbox::new(self, binds)?;
            self.bench_disks(&tools, &sandbox)?;
            self.bench_memory(&tools, &sandbox, &runtime, &local)
        })();
        if result.is_err() {
            self.host.begin_compensation();
        }
        let mut removed = Ok(());
        for path in made.iter().rev() {
            removed = removed.and(remove_tree(path));
        }
        after_recovery(
            self.host.admission(),
            result,
            removed,
            "td-db bench cleanup",
        )?;
        self.event("td-db bench recorded")?;
        Ok(())
    }

    fn bench_disks(&mut self, tools: &Path, sandbox: &Sandbox<'_>) -> R<()> {
        let admission = self.host.admission();
        let mut rows = Vec::new();
        for (source, target) in &sandbox.binds {
            let free = free_bytes_in(self.host, source)?;
            let limit = free.saturating_sub(space::RESERVE);
            require(limit > GIB, "too little free space for the td-db bench")?;
            let step = fmt_in(admission, format_args!("bench-{}", name(target)?))?;
            let out = sandbox.run(
                &step,
                &child_in(admission, tools, "td-db-bench")?,
                &[
                    OsStr::new("commit"),
                    OsStr::new("--dir"),
                    target.as_os_str(),
                ],
                limit,
                Duration::from_secs(1800),
            )?;
            let mount = mount_of(self.host, source)?;
            let row = tddb::bench_json(admission, &mount, &out)?;
            let sync = tddb::bench_case(&out, "commit/group of 1, its sync")
                .ok_or("td-db-bench reported no sync")?;
            td_alloc::push_in(admission, &mut rows, row)?;
            self.event(&fmt_in(
                admission,
                format_args!(
                    "td-db bench on {mount}: a commit's sync takes {:.2} ms (median of {})",
                    sync.median as f64 / 1e6,
                    sync.samples
                ),
            )?)?;
        }
        self.retain([("tddb_bench", Json::Arr(rows))])
    }

    fn bench_memory(
        &mut self,
        tools: &Path,
        sandbox: &Sandbox<'_>,
        runtime: &Path,
        local: &Path,
    ) -> R<()> {
        let admission = self.host.admission();
        let server = child_in(admission, tools, "td-db-server")?;
        let schema = child_in(admission, tools, "schema.tdb")?;
        let (text, _) = read_file(admission, &schema, 4 << 20)?;
        let roles = tddb::schema_roles(admission, std::str::from_utf8(&text)?)?;
        let gid = self
            .host
            .out(self.host.cmd("id").args(["-g", "--", "td-mta"]))?
            .parse::<u32>()?;
        let config = tddb::config(admission, &roles, gid)?;
        let conf = child_in(admission, runtime, "td-db.conf")?;
        fs::write(&conf, config.as_bytes())?;
        fs::set_permissions(&conf, fs::Permissions::from_mode(0o640))?;
        self.host
            .run(self.host.cmd("chown").arg("root:td-mta").arg(&conf))?;
        let target = child_in(admission, runtime, "local")?;
        let store = child_in(admission, &target, "memory.store")?;
        let run = child_in(admission, &target, "run")?;
        service_dir(self.host, &child_in(admission, local, "run")?)?;
        sandbox.run(
            "create",
            &server,
            &[
                OsStr::new("create"),
                OsStr::new("--store"),
                store.as_os_str(),
                OsStr::new("--size"),
                OsStr::new(MEMORY_STORE),
                OsStr::new("--schema"),
                schema.as_os_str(),
            ],
            GIB,
            Duration::from_secs(300),
        )?;
        let unit = sandbox.start(
            "serve",
            &server,
            &[
                OsStr::new("serve"),
                OsStr::new("--store"),
                store.as_os_str(),
                OsStr::new("--run"),
                run.as_os_str(),
                OsStr::new("--config"),
                conf.as_os_str(),
            ],
            GIB,
        )?;
        let measured = (|| -> R<Json> {
            // The admin socket is bound last, once every role's is.
            let admin = child_in(admission, local, "run/admin/socket")?;
            self.wait(120, "td-db server startup", || {
                let state = unit_state(self.host, &unit)?;
                if !running(&state) {
                    let text = sandbox
                        .log_path("serve")
                        .and_then(|log| log_text(self.host, &log));
                    let last = match &text {
                        Ok(text) => last_line(text),
                        Err(_) => "its log is unreadable",
                    };
                    return Err(fmt_in(
                        self.host.admission(),
                        format_args!("the td-db server stopped ({state}; tddb-serve.log): {last}"),
                    )?
                    .into());
                }
                socket_ready(&admin)
            })?;
            let stats = sandbox.run(
                "stats",
                &server,
                &[OsStr::new("stats"), OsStr::new("--run"), run.as_os_str()],
                GIB,
                Duration::from_secs(60),
            )?;
            let charged =
                tddb::stat(&stats, "memory_bytes").ok_or("td-db stats named no memory_bytes")?;
            let pid = self.pid(&unit)?;
            let (resident, peak) = process_memory(
                admission,
                Path::new(&fmt_in(admission, format_args!("/proc/{pid}/status"))?),
            )?;
            let mut row = Json::Obj(Vec::new());
            set_in(
                admission,
                &mut row,
                "config",
                Json::Str(owned_in(admission, &config)?),
            )?;
            for (key, value) in [
                ("memory_bytes", charged),
                ("resident_bytes", resident),
                ("peak_resident_bytes", peak),
            ] {
                set_in(admission, &mut row, key, tddb::number(admission, value)?)?;
            }
            sandbox.run(
                "stop",
                &server,
                &[OsStr::new("stop"), OsStr::new("--run"), run.as_os_str()],
                GIB,
                Duration::from_secs(60),
            )?;
            Ok(row)
        })();
        if measured.is_err() {
            self.host.begin_compensation();
        }
        let stopped = stop_unit(self.host, &unit);
        let row = match measured {
            Ok(row) => stopped.map(|()| row)?,
            Err(error) => {
                return after_recovery(
                    self.host.admission(),
                    Err(error),
                    stopped,
                    "stopping the td-db server",
                )
            }
        };
        let charged = row
            .get("memory_bytes")
            .and_then(Json::as_u64)
            .ok_or("memory_bytes")?;
        self.retain([("tddb_memory", row)])?;
        self.event(&fmt_in(
            admission,
            format_args!(
                "td-db server at the candidate configuration: {} MiB charged",
                charged >> 20
            ),
        )?)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/activation_tddb.rs"]
mod tests;
