//! Select a tested main revision and submit a pinned, standalone operator job.
use crate::common::{child_in, digest_in, digest_reader_in, fmt_in, owned_in, require_in, set_in};
use crate::{
    activate::{
        binaries::{dropin_program, BINARIES_DROPIN, DEBIAN_SOURCE},
        integer, timestamp, FENCE,
    },
    common::{
        allocation_error, banner_minor, optional, postgres_minor, require, store_basename, Host,
        DEBIAN_LIBRARIES, DEBIAN_TOOLS,
    },
    probes::now,
    target::{HostConfig, Target, HOST_CONFIG},
    R,
};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use td_json::Json;

#[path = "launcher_checks.rs"]
mod checks;
#[path = "launcher_closure.rs"]
mod closure;
#[path = "launcher_converge.rs"]
mod converge;
#[path = "launcher_files.rs"]
mod files;
#[path = "launcher_host_key.rs"]
mod host_key;

const RELEASES: &str = "/opt/td-mta/lib/td-mta/releases/git-";
const OPERATORS: &str = "/opt/td-mta/lib/td-mta/deploy";
/// The refusal of an irreversible deployment that names no migration.
const UNNAMED: &str = "an irreversible deployment names its migration: pass --irreversible --schema-target N --revision HEX together";
/// The refusal when main no longer selects an authorised revision.
const MOVED: &str = "main no longer selects the revision --revision authorised: its migration needs its own decision";
/// A td-db job's refusal of any other operation or option.
const TDDB_ALONE: &str = "a td-db job is its own job: it keeps the live release, touches no service and takes only --config";
/// An `--all` job whose receipt does not say it retired early.
const NOT_EARLY: &str = "the job finished without recording an early retirement (rollback_retire_mode is not all): its receipt says what it removed";
const HELP: &str = "Usage: td-mta/deploy [--skip-tests] [OPTIONS]
       td-mta/deploy --postgres-binaries [--to-debian] [OPTIONS]
       td-mta/deploy --retire-rollback --irreversible [--all] [OPTIONS]
       td-mta/deploy --recover [OPTIONS]
       td-mta/deploy --rollback [OPTIONS]
       td-mta/deploy --restore-shared-services [OPTIONS]
       td-mta/deploy --refresh-notifications [--config FILE]
       td-mta/deploy --td-db-bench [--config FILE]
       td-mta/deploy --td-db-rehearsal [--config FILE]
       td-mta/deploy --converge-config [--plan | --expect-digest HEX] [OPTIONS]
       td-mta/deploy --write-target --host HOST --host-name NAME --account ACCOUNT
         --identity KEY --jmap-account ACCOUNT --jmap-url URL
         [--host-key-sha256 SHA256:FP] [--config FILE] [--replace]
       td-mta/deploy --provision-host --build-account ACCOUNT --build-home DIR
         --public-name NAME [--config FILE] [--replace]
Options: [--window-seconds 1..3600] [--jmap-account ACCOUNT] [--config FILE]
  [--irreversible --schema-target N --revision HEX] (required by a
  deployment that migrates the database: authorises the migration of
  that revision to schema N, as the refusal names it)
Test fetched origin/main with the mail and PostgreSQL suites and deploy it,
or switch its PostgreSQL from the Debian one or another td closure to td's
source-built one, applying what the reviewed minor-release table says each
release in between needs; --to-debian returns it to the retained Debian one.
--retire-rollback deletes rollback material older than seven days: earlier
job directories, physical recovery copies, and the Debian PostgreSQL tree
once a verified switch left it; --all deletes it whatever its age, once a
ready scheduled backup is newer than all of it, and with it --to-debian,
--rollback and the recovery copies. --recover finishes or rolls back a job
whose controller stopped inside its writer fence, as that controller
would have, keeping the live release otherwise. --rollback reactivates
the release replaced by the activation that installed the live one,
when that activation migrated nothing. --restore-shared-services returns
from the identity cutover that installed the live release to the shared
service identities; --refresh-notifications rederives the isolated
notification configuration from the managed config.json.
--td-db-bench builds the td-db tools from the live release's revision if
absent and records td-db's commit and sync latency on this host's disks and
its server's memory at td-mta's candidate configuration; --td-db-rehearsal
takes a verified base backup, restores it to a scratch PostgreSQL in a private
namespace and converts, imports, verifies and compares it there, recording
each step's time and the sizes. Neither touches a service.
--converge-config converges the selected configuration to the live release's
defaults plus its td-mta/production-overrides.conf; --plan only reports, and
--expect-digest applies only the configuration a plan reported.
Every command ends with a td-mta-deploy-outcome JSON line.
The target is FILE, else $XDG_CONFIG_HOME/td-mta-deploy/target.json, else
~/.config/td-mta-deploy/target.json (td-mta/PRODUCTION.md). --write-target
writes that file; --provision-host then prepares the host's build account
and installs its /var/lib/td-mta-operator/host.json. Either refuses to
change an existing file that says something else unless --replace.
--host-key-sha256 enrolls the host key with that fingerprint, obtained
over another channel, in FILE.known_hosts, which every SSH connection
then trusts alone.";
struct Options<'a> {
    skip: bool,
    budget: u64,
    account: Option<&'a str>,
    config: Option<&'a str>,
    window: bool,
    binaries: bool,
    to_debian: bool,
    retire: bool,
    /// Retire all rollback material, whatever its age.
    all: bool,
    recover: bool,
    rollback: bool,
    restore: bool,
    refresh: bool,
    /// td-db's bench on this host.
    bench: bool,
    /// td-db's rehearsal on a scratch copy of the database.
    rehearse: bool,
    irreversible: bool,
    converge: bool,
    plan: bool,
    expect: Option<&'a str>,
    /// The schema version an irreversible deployment may migrate to.
    schema_target: Option<u64>,
    /// The revision an irreversible deployment authorises.
    revision: Option<&'a str>,
}
fn parse<'a>(admission: &td_alloc::Alloc, args: &'a [String]) -> R<Options<'a>> {
    let mut out = Options {
        skip: false,
        budget: 60,
        account: None,
        config: None,
        window: false,
        binaries: false,
        to_debian: false,
        retire: false,
        all: false,
        recover: false,
        rollback: false,
        restore: false,
        refresh: false,
        bench: false,
        rehearse: false,
        irreversible: false,
        converge: false,
        plan: false,
        expect: None,
        schema_target: None,
        revision: None,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--skip-tests" => out.skip = true,
            "--window-seconds" => {
                out.budget = it.next().ok_or("missing window")?.parse()?;
                out.window = true;
                require_in(
                    admission,
                    (1..=3600).contains(&out.budget),
                    "window must be 1..3600 seconds",
                )?;
            }
            "--jmap-account" => out.account = Some(it.next().ok_or("missing JMAP account")?),
            "--config" => out.config = Some(it.next().ok_or("missing target configuration")?),
            "--postgres-binaries" => out.binaries = true,
            "--to-debian" => out.to_debian = true,
            "--retire-rollback" => out.retire = true,
            "--all" => out.all = true,
            "--recover" => out.recover = true,
            "--rollback" => out.rollback = true,
            "--restore-shared-services" => out.restore = true,
            "--refresh-notifications" => out.refresh = true,
            "--td-db-bench" => out.bench = true,
            "--td-db-rehearsal" => out.rehearse = true,
            "--irreversible" => out.irreversible = true,
            "--converge-config" => out.converge = true,
            "--plan" => out.plan = true,
            "--expect-digest" => {
                let digest = it.next().ok_or("missing expected digest")?;
                require_in(
                    admission,
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                    "invalid expected digest",
                )?;
                out.expect = Some(digest);
            }
            "--schema-target" => {
                let target = it.next().ok_or("missing schema target")?;
                require_in(
                    admission,
                    !target.is_empty() && target.bytes().all(|b| b.is_ascii_digit()),
                    "invalid schema target",
                )?;
                out.schema_target = Some(target.parse().map_err(|_| "invalid schema target")?);
            }
            "--revision" => {
                let revision = it.next().ok_or("missing revision")?;
                require_in(
                    admission,
                    revision.len() == 40
                        && revision
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "--revision takes the 40-hex revision the refusal names",
                )?;
                out.revision = Some(revision);
            }
            other => {
                return Err(td_alloc::format_in(
                    admission,
                    format_args!("unknown option {other}: td-mta/deploy --help lists them"),
                )?
                .into())
            }
        }
    }
    require_in(
        admission,
        !(out.binaries && out.skip),
        "a PostgreSQL operation keeps the live release and selects no revision",
    )?;
    require_in(
        admission,
        out.binaries || !out.to_debian,
        "--to-debian belongs to --postgres-binaries",
    )?;
    require_in(
        admission,
        out.retire || !out.all,
        "--all belongs to --retire-rollback",
    )?;
    require_in(
        admission,
        !(out.retire && (out.binaries || out.skip || out.window)),
        "retiring rollback material is its own job and has no writer window",
    )?;
    require_in(
        admission,
        !(out.recover
            && (out.binaries || out.skip || out.window || out.retire || out.irreversible)),
        "recovery is its own job: it takes no other operation",
    )?;
    require_in(
        admission,
        !(out.rollback
            && (out.binaries || out.skip || out.retire || out.recover || out.irreversible)),
        "a rollback is its own binary-only activation",
    )?;
    let others = out.binaries
        || out.skip
        || out.retire
        || out.recover
        || out.rollback
        || out.irreversible
        || out.converge;
    require_in(
        admission,
        !(out.restore && (others || out.refresh)),
        "restoring the shared service identities is its own job",
    )?;
    require_in(
        admission,
        !(out.refresh && (others || out.window || out.account.is_some())),
        "refreshing notifications is its own job and touches no service",
    )?;
    require_in(
        admission,
        !((out.bench || out.rehearse)
            && (others
                || out.restore
                || out.refresh
                || out.window
                || out.account.is_some()
                || (out.bench && out.rehearse))),
        TDDB_ALONE,
    )?;
    require_in(
        admission,
        out.irreversible || !out.retire,
        "retiring rollback material cannot be undone: pass --irreversible",
    )?;
    require_in(
        admission,
        !(out.irreversible && out.binaries),
        "--irreversible applies to a deployment or --retire-rollback",
    )?;
    require_in(
        admission,
        !(out.converge
            && (out.skip
                || out.binaries
                || out.retire
                || out.recover
                || out.rollback
                || out.irreversible
                || out.window)),
        "configuration convergence keeps the live release, is its own job and has no writer window",
    )?;
    require_in(
        admission,
        out.converge || out.expect.is_none(),
        "--expect-digest applies to --converge-config",
    )?;
    require_in(
        admission,
        out.converge || !out.plan,
        "--plan applies to --converge-config",
    )?;
    require_in(
        admission,
        !(out.plan && out.expect.is_some()),
        "--expect-digest binds an apply to a plan",
    )?;
    let deploying = out.irreversible && !out.retire;
    require_in(
        admission,
        deploying == out.revision.is_some() && deploying == out.schema_target.is_some(),
        UNNAMED,
    )?;
    Ok(out)
}
/// A file's text as the remote command printed it, which loses its final
/// newline.
fn remote_text(admission: &td_alloc::Alloc, output: &str) -> R<String> {
    let mut text = owned_in(admission, output.trim_end_matches('\n'))?;
    td_alloc::push_str_in(admission, &mut text, "\n")?;
    Ok(text)
}
fn revision(value: &str) -> Result<&str, &'static str> {
    (value.len() == 40
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
    .then_some(value)
    .ok_or("invalid Git revision")
}
fn advertised(text: &str) -> Result<&str, &'static str> {
    let mut fields = text.split_whitespace();
    let v = revision(fields.next().ok_or("missing main")?)?;
    (fields.next() == Some("refs/heads/main") && fields.next().is_none())
        .then_some(v)
        .ok_or("unexpected main advertisement")
}
fn live_path(path: &str) -> Result<&str, &'static str> {
    revision(
        path.strip_prefix(RELEASES)
            .and_then(|v| v.strip_suffix("/td-mta"))
            .ok_or("unrecognized live release")?,
    )
}
fn quote(admission: &td_alloc::Alloc, text: &str, out: &mut String) -> R<()> {
    td_alloc::push_str_in(admission, out, "'")?;
    for (i, segment) in text.split('\'').enumerate() {
        if i > 0 {
            td_alloc::push_str_in(admission, out, "'\\''")?;
        }
        td_alloc::push_str_in(admission, out, segment)?;
    }
    td_alloc::push_str_in(admission, out, "'")?;
    Ok(())
}
fn words(admission: &td_alloc::Alloc, parts: &[&str]) -> R<String> {
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i != 0 {
            td_alloc::push_str_in(admission, &mut out, " ")?;
        }
        quote(admission, part, &mut out)?;
    }
    Ok(out)
}
struct Local<'a> {
    host: &'a Host,
    root: PathBuf,
    destination: String,
    key: PathBuf,
    /// Trust exactly the enrolled host key, when there is one.
    ssh_options: Vec<String>,
}
// A caller inside a Git hook may have exported its own worktree and index.
fn clear_git_location(command: &mut Command) -> &mut Command {
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SHALLOW_FILE",
        "GIT_GRAFT_FILE",
        "GIT_PREFIX",
        "GIT_IMPLICIT_WORK_TREE",
    ] {
        command.env_remove(name);
    }
    command.env("GIT_NO_REPLACE_OBJECTS", "1")
}
impl Local<'_> {
    fn git(&self) -> Command {
        let mut c = Command::new("git");
        clear_git_location(&mut c).current_dir(&self.root);
        c
    }
    fn ssh(&self, args: &[&str]) -> R<Command> {
        let mut c = Command::new("ssh");
        c.args([
            "-T",
            "-oConnectTimeout=10",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oIdentitiesOnly=yes",
        ])
        .args(&self.ssh_options)
        .arg("-i")
        .arg(&self.key)
        .arg(&self.destination)
        .arg(words(self.host.admission(), args)?);
        Ok(c)
    }
    fn remote(&self, args: &[&str]) -> R<String> {
        self.host.out(&mut self.ssh(args)?)
    }
    fn sudo(&self, args: &[&str]) -> R<String> {
        let admission = self.host.admission();
        let count = args.len().checked_add(2).ok_or(td_alloc::Error)?;
        let mut command = td_alloc::with_capacity_in(admission, count)?;
        td_alloc::extend_from_slice_in(admission, &mut command, &["sudo", "-n"])?;
        td_alloc::extend_from_slice_in(admission, &mut command, args)?;
        self.remote(&command)
    }
    fn is_ancestor(&self, earlier: &str, later: &str) -> R<bool> {
        let status = self
            .host
            .exec(
                self.git()
                    .args(["merge-base", "--is-ancestor", earlier, later]),
                &[],
                Duration::from_secs(30),
                false,
            )?
            .status;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err("git ancestry lookup failed".into()),
        }
    }
    fn origin_revisions(&self) -> R<(String, String)> {
        let admission = self.host.admission();
        let ad = self.host.out(self.git().args([
            "ls-remote",
            "--exit-code",
            "--refs",
            "origin",
            "refs/heads/main",
        ]))?;
        let tip = td_alloc::string_in(admission, advertised(&ad)?)?;
        self.host.run(self.git().args([
            "fetch",
            "--no-write-fetch-head",
            "--no-tags",
            "origin",
            &tip,
        ]))?;
        let controller = self
            .host
            .out(self.git().args(["rev-parse", "HEAD^{commit}"]))?;
        revision(&controller)?;
        self.host.run(self.git().args([
            "diff",
            "--quiet",
            &controller,
            "--",
            "td-mta/deploy",
            "td-mta/src/bin/td-mta-deploy",
            "td-mta/Cargo.toml",
            "td-mta/Cargo.lock",
        ]))?;
        let submitted = self.host.out(self.git().args([
            "for-each-ref",
            "--contains",
            &controller,
            "--format=%(refname)",
            "refs/remotes/origin/",
        ]))?;
        require_in(
            admission,
            !submitted.is_empty() || self.is_ancestor(&controller, &tip)?,
            "controller revision has not been submitted",
        )?;
        Ok((tip, controller))
    }
    fn select<'r>(&self, tip: &'r str, live: &'r str, forward: bool) -> R<&'r str> {
        require_in(
            self.host.admission(),
            self.is_ancestor(live, tip)?,
            "live release is not an ancestor of advertised main",
        )?;
        Ok(if forward { tip } else { live })
    }
    fn read_record(&self, path: &str) -> R<Option<Json>> {
        optional(
            self.sudo(&["cat", path])
                .and_then(|text| crate::parse_json(self.host.admission(), text.as_bytes())),
        )
    }
    fn save(&self, path: &str, value: &Json) -> R<()> {
        self.save_bytes(
            path,
            fmt_in(self.host.admission(), format_args!("{value}"))?.as_bytes(),
        )
    }
    /// Replace `path` on the host with a root-owned mode-0600 file.
    fn save_bytes(&self, path: &str, bytes: &[u8]) -> R<()> {
        let tmp = fmt_in(self.host.admission(), format_args!("{path}.pending"))?;
        self.host.exec(
            &mut self.ssh(&["sudo", "-n", "install", "-m", "0600", "/dev/stdin", &tmp])?,
            bytes,
            Duration::from_secs(30),
            true,
        )?;
        self.sudo(&["mv", "-T", &tmp, path])?;
        self.sudo(&["sync", "-f", path])?;
        Ok(())
    }
    /// The exit status of `args` on the host, run as the login account.
    fn remote_status(&self, args: &[&str]) -> R<Option<i32>> {
        Ok(self
            .host
            .exec(&mut self.ssh(args)?, &[], Duration::from_secs(40), false)?
            .status
            .code())
    }
    fn upload(&self, file: &Path, dst: &str, mode: &str) -> R<()> {
        let mut c = self.ssh(&["sudo", "-n", "install", "-m", mode, "/dev/stdin", dst])?;
        let out = c.stdin(File::open(file)?).stdout(Stdio::null()).status()?;
        require(out.success(), "upload failed")
    }
    // Into the root-only job directory, checked there.
    fn send_nar(&self, built: &closure::Built, job: &str) -> R<()> {
        let dst = fmt_in(
            self.host.admission(),
            format_args!("{job}/{}.nar", built.basename),
        )?;
        self.upload(&built.nar, &dst, "0600")?;
        require(
            self.sudo(&["sha256sum", "--", &dst])?
                .split_whitespace()
                .next()
                == Some(&built.sha256),
            "uploaded NAR mismatch",
        )
    }
    // Early and read-only, before a build of up to hours: the live server,
    // `debian` or the td closure's PostgreSQL output, and its release,
    // which the minor-release table must list.
    fn live_release(&self) -> R<(String, u32)> {
        let admission = self.host.admission();
        // Found whether or not its directory exists.
        let found = self.sudo(&[
            "find",
            "/etc/systemd/system",
            "-maxdepth",
            "2",
            "-path",
            BINARIES_DROPIN,
            "-type",
            "f",
        ])?;
        if found.trim().is_empty() {
            return Ok((owned_in(admission, DEBIAN_SOURCE)?, self.debian_release()?));
        }
        let text = remote_text(admission, &self.sudo(&["cat", "--", BINARIES_DROPIN])?)?;
        let program = dropin_program(&text)?;
        let banner = self.sudo(&["env", "-i", program, "--version"])?;
        let minor = banner_minor(&banner)?;
        crate::postgres_minors::covered(minor)?;
        let basename = program
            .strip_prefix("/td/store/")
            .and_then(|rest| rest.split_once('/'))
            .map(|(name, _)| name)
            .ok_or("the PostgreSQL binaries drop-in names no td-built server")?;
        Ok((owned_in(admission, basename)?, minor))
    }
    // The retained Debian release, which the minor-release table must list.
    fn debian_release(&self) -> R<u32> {
        let admission = self.host.admission();
        let library = fmt_in(
            admission,
            format_args!("LD_LIBRARY_PATH={DEBIAN_LIBRARIES}"),
        )?;
        let server = child_in(admission, Path::new(DEBIAN_TOOLS), "postgres")?;
        let banner = self.sudo(&[
            "env",
            "-i",
            &library,
            server.to_str().ok_or("Debian path")?,
            "--version",
        ])?;
        let minor = banner_minor(&banner)?;
        crate::postgres_minors::covered(minor)?;
        Ok(minor)
    }
    /// What `job` needs on the host's filesystems, as root reads them over
    /// SSH, refusing when one is short.
    fn free_space(&self, job: crate::space::Job, sizes: crate::space::Sizes) -> R<()> {
        use crate::space;
        let admission = self.host.admission();
        let run = |args: &[&str]| -> R<(Option<i32>, String)> {
            let mut command = Vec::new();
            td_alloc::extend_from_slice_in(
                admission,
                &mut command,
                &["sudo", "-n", "env", "LC_ALL=C"],
            )?;
            td_alloc::extend_from_slice_in(admission, &mut command, args)?;
            let output = self.host.exec(
                &mut self.ssh(&command)?,
                &[],
                Duration::from_secs(40),
                false,
            )?;
            // ssh's own failure is not the command's.
            if output.status.code() == Some(255) {
                return Err("SSH failed measuring free space".into());
            }
            Ok((
                output.status.code(),
                td_alloc::string_in(admission, std::str::from_utf8(&output.stdout)?.trim())?,
            ))
        };
        let verdicts = space::measure(admission, job, sizes, &run)?;
        match space::refusal(admission, job, &verdicts)? {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }
    /// Room for the built closure's NARs in the job directory, and in the
    /// store for those of paths it does not hold yet.
    fn upload_space(&self, built: &[closure::Built]) -> R<()> {
        let mut sizes = crate::space::Sizes::default();
        for item in built {
            let size = fs::metadata(&item.nar)?.len();
            sizes.upload = sizes
                .upload
                .checked_add(size)
                .ok_or("closure size overflow")?;
            let path = td_alloc::format_in(
                self.host.admission(),
                format_args!("/td/store/{}", item.basename),
            )?;
            if self.remote_status(&["sudo", "-n", "test", "-e", &path])? != Some(0) {
                sizes.unpack = sizes
                    .unpack
                    .checked_add(size)
                    .ok_or("closure size overflow")?;
            }
        }
        self.free_space(crate::space::Job::Upload, sizes)
    }
    fn cargo(&self, checkout: &Path) -> R<Command> {
        let mut build = Command::new("cargo");
        build.current_dir(checkout);
        // The Guix seed puts its host GCC runtime outside the dynamic loader's
        // search path. Cargo's build scripts and proc macros run on that host.
        if Path::new("/gnu/store").is_dir() {
            let runtime = self
                .host
                .out(Command::new("cc").arg("-print-file-name=libgcc_s.so.1"))?;
            let path = Path::new(&runtime);
            if path.is_absolute() && path.is_file() {
                let mut directory = fs::canonicalize(path)?;
                require_in(
                    self.host.admission(),
                    directory.pop(),
                    "compiler runtime directory",
                )?;
                let previous = std::env::var_os("LD_LIBRARY_PATH");
                let inherited = previous.iter().flat_map(std::env::split_paths);
                build.env(
                    "LD_LIBRARY_PATH",
                    std::env::join_paths(std::iter::once(directory).chain(inherited))?,
                );
            }
        }
        Ok(build)
    }
    fn artifact(&self, temp: &Path, controller: &str) -> R<PathBuf> {
        let admission = self.host.admission();
        let checkout = child_in(admission, temp, "source")?;
        self.host.exec(
            self.git()
                .args(["clone", "--quiet", "--shared", "--no-checkout", "--"])
                .arg(&self.root)
                .arg(&checkout),
            &[],
            Duration::from_secs(150),
            true,
        )?;
        self.host.exec(
            self.git()
                .arg("-C")
                .arg(&checkout)
                .args(["checkout", "--quiet", "--detach", controller]),
            &[],
            Duration::from_secs(150),
            true,
        )?;
        let target = child_in(admission, temp, "target")?;
        let mut build = self.cargo(&checkout)?;
        build
            .args(["build","--frozen","--release","--target","x86_64-unknown-linux-musl","--bin","td-mta-deploy","--manifest-path","td-mta/Cargo.toml","--target-dir"]).arg(&target)
            .env("CARGO_ENCODED_RUSTFLAGS",fmt_in(admission, format_args!("-Clinker=rust-lld\x1f-Ctarget-feature=+crt-static\x1f--remap-path-prefix={}=/td-deploy-source",checkout.display()))?);
        require(
            build.status()?.success(),
            "building pinned static controller failed",
        )?;
        let bin = child_in(
            admission,
            &target,
            "x86_64-unknown-linux-musl/release/td-mta-deploy",
        )?;
        let report = self.host.out(
            Command::new("readelf")
                .env("LC_ALL", "C")
                .args(["-h", "-l", "-d", "-W"])
                .arg(&bin),
        )?;
        require(
            report.contains("Advanced Micro Devices X86-64")
                && !report.contains("INTERP")
                && !report.contains("(NEEDED)"),
            "operator requires a static x86-64 Linux executable",
        )?;
        Ok(bin)
    }
    fn install(&self, bin: &Path, controller: &str, job: &str) -> R<(String, String)> {
        let admission = self.host.admission();
        let hash = digest_in(admission, bin)?;
        let dir = fmt_in(admission, format_args!("{OPERATORS}/{controller}/{hash}"))?;
        let installed = fmt_in(admission, format_args!("{dir}/td-mta-deploy"))?;
        self.sudo(&["install", "-d", "-m", "0755", &dir])?;
        let jobname = job.rsplit('/').next().ok_or("job name")?;
        let stage = fmt_in(admission, format_args!("{dir}/.{jobname}"))?;
        self.upload(bin, &stage, "0755")?;
        require(
            self.sudo(&["sha256sum", "--", &stage])?
                .split_whitespace()
                .next()
                == Some(&hash),
            "uploaded controller mismatch",
        )?;
        // A previously published content address is immutable, even during retries.
        let publish = self.host.exec(
            &mut self.ssh(&["sudo", "-n", "ln", "-T", "--", &stage, &installed])?,
            &[],
            Duration::from_secs(30),
            false,
        )?;
        self.sudo(&["rm", "--", &stage])?;
        if !publish.status.success() {
            require(
                self.sudo(&["stat", "-c", "%u:%g:%a:%F", "--", &installed])?
                    == "0:0:755:regular file",
                "invalid retained controller",
            )?;
        }
        require(
            self.sudo(&["sha256sum", "--", &installed])?
                .split_whitespace()
                .next()
                == Some(&hash),
            "retained controller digest",
        )?;
        self.sudo(&["sync", "-f", &installed])?;
        self.sudo(&[
            "ln",
            "-s",
            "--",
            &installed,
            &fmt_in(admission, format_args!("{job}/td-mta-deploy"))?,
        ])?;
        Ok((installed, hash))
    }
    fn qualify_jmap(&self, account: &str, url: &str) -> R<f64> {
        fn request(admission: &td_alloc::Alloc, command: &str, account: Option<&str>) -> R<Json> {
            let mut j = Json::Obj(Vec::new());
            set_in(
                admission,
                &mut j,
                "command",
                Json::Str(owned_in(admission, command)?),
            )?;
            if let Some(a) = account {
                set_in(
                    admission,
                    &mut j,
                    "account",
                    Json::Str(owned_in(admission, a)?),
                )?;
            }
            Ok(j)
        }
        let invoke = |requests: &[Json]| -> R<Vec<Json>> {
            let mut input = String::new();
            for j in requests {
                td_alloc::push_str_in(
                    self.host.admission(),
                    &mut input,
                    &fmt_in(self.host.admission(), format_args!("{j}\n"))?,
                )?;
            }
            let p = self.host.exec(
                Command::new("td-mail").current_dir(&self.root).arg("--cli"),
                input.as_bytes(),
                Duration::from_secs(30),
                true,
            )?;
            let mut rows = Vec::new();
            for line in std::str::from_utf8(&p.stdout)?
                .lines()
                .filter(|s| s.starts_with('{'))
            {
                let row = crate::parse_json(self.host.admission(), line.as_bytes())?;
                require(
                    row.get("ok").and_then(Json::as_bool) == Some(true),
                    "public JMAP check failed",
                )?;
                td_alloc::push_in(self.host.admission(), &mut rows, row)?;
            }
            require(rows.len() == requests.len(), "missing JMAP response")?;
            Ok(rows)
        };
        let first = invoke(&[request(self.host.admission(), "list_accounts", None)?])?;
        let accounts = first
            .first()
            .and_then(|r| r.get("accounts").and_then(Json::as_arr))
            .ok_or("JMAP accounts")?;
        require(
            accounts.iter().any(|a| {
                a.get("name").and_then(Json::as_str) == Some(account)
                    && a.get("well_known_url").and_then(Json::as_str) == Some(url)
            }),
            "production discovery URL required",
        )?;
        let rows = invoke(&[
            request(self.host.admission(), "connect", Some(account))?,
            request(self.host.admission(), "list_mailboxes", None)?,
        ])?;
        require(
            rows.last()
                .and_then(|v| v.get("mailboxes").and_then(Json::as_arr))
                .is_some_and(|m| !m.is_empty()),
            "public JMAP mailbox qualification",
        )?;
        now()
    }
}
/// Load the selected target configuration and connect using the enrolled host key.
fn session<'a>(host: &'a Host, config: Option<&str>) -> R<(Local<'a>, Target)> {
    let admission = host.admission();
    let root = PathBuf::from(host.out(
        clear_git_location(&mut Command::new("git")).args(["rev-parse", "--show-toplevel"]),
    )?);
    let home = operator_home(admission)?;
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let path = crate::target::target_path(admission, config.map(Path::new), &home, xdg.as_deref())?;
    let target = Target::load(admission, &path, &home)?;
    let ssh_options = host_key::ssh_options(admission, &path)?;
    let local = Local {
        ssh_options,
        host,
        root,
        destination: td_alloc::string_in(admission, &target.destination)?,
        key: PathBuf::from(td_alloc::string_in(
            admission,
            target
                .identity
                .to_str()
                .ok_or("deploy target: invalid identity")?,
        )?),
    };
    Ok((local, target))
}
fn operator_home(admission: &td_alloc::Alloc) -> R<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("operator home")?);
    require_in(
        admission,
        home.is_absolute(),
        "operator home must be absolute",
    )?;
    Ok(home)
}
/// A command saved by the decision or assembled from borrowed arguments.
enum Words<'a> {
    Parts(&'a [&'a str], &'a [&'a str]),
    Carried(&'a [&'a str], &'a [String]),
    Saved(&'a [String]),
}
struct Next<'a> {
    argv: Words<'a>,
    needs: &'a [&'a str],
}
enum Detail<'a> {
    Text(&'a str),
    Number(u64),
    Value(&'a Json),
    Command(Next<'a>),
}
struct Outcome<'a> {
    result: &'a str,
    host_key: Option<&'a str>,
    error: Option<&'a str>,
    details: &'a [(&'a str, Option<Detail<'a>>)],
    next: Option<Next<'a>>,
}

fn write_words<'a>(
    out: &mut std::fmt::Formatter<'_>,
    words: impl Iterator<Item = &'a str>,
) -> std::fmt::Result {
    out.write_str("[")?;
    for (i, word) in words.enumerate() {
        if i != 0 {
            out.write_str(",")?;
        }
        td_json::write_escaped(word, out)?;
    }
    out.write_str("]")
}

impl std::fmt::Display for Next<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("{\"argv\":")?;
        match self.argv {
            Words::Parts(prefix, carried) => {
                write_words(out, prefix.iter().chain(carried).copied())?
            }
            Words::Carried(prefix, args) => {
                write_words(out, prefix.iter().copied().chain(converge::carried(args)))?
            }
            Words::Saved(words) => write_words(out, words.iter().map(String::as_str))?,
        }
        out.write_str(",\"needs\":")?;
        write_words(out, self.needs.iter().copied())?;
        out.write_str("}")
    }
}

impl std::fmt::Display for Outcome<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("{\"result\":")?;
        td_json::write_escaped(self.result, out)?;
        for (key, text) in [("host_key", self.host_key), ("error", self.error)] {
            if let Some(text) = text {
                write!(out, ",\"{key}\":")?;
                td_json::write_escaped(text, out)?;
            }
        }
        for (key, detail) in self.details {
            if let Some(detail) = detail {
                out.write_str(",")?;
                td_json::write_escaped(key, out)?;
                out.write_str(":")?;
                match detail {
                    Detail::Text(text) => td_json::write_escaped(text, out)?,
                    Detail::Number(n) => write!(out, "{n}")?,
                    Detail::Value(value) => write!(out, "{value}")?,
                    Detail::Command(command) => write!(out, "{command}")?,
                }
            }
        }
        out.write_str(",\"next\":")?;
        match &self.next {
            Some(next) => write!(out, "{next}")?,
            None => out.write_str("null")?,
        }
        out.write_str("}")
    }
}

fn outcome_line(admission: &td_alloc::Alloc, outcome: &Outcome<'_>) -> R<String> {
    for (index, (name, value)) in outcome.details.iter().enumerate() {
        if value.is_some()
            && (["result", "host_key", "error", "next"].contains(name)
                || outcome
                    .details
                    .iter()
                    .take(index)
                    .any(|(previous, value)| previous == name && value.is_some()))
        {
            return Err("outcome details reuse a member name".into());
        }
    }
    Ok(td_alloc::format_in(
        admission,
        format_args!("td-mta-deploy-outcome {outcome}\n"),
    )?)
}

fn write_outcome(
    admission: &td_alloc::Alloc,
    out: &mut impl std::io::Write,
    outcome: &Outcome<'_>,
) -> R<()> {
    out.write_all(outcome_line(admission, outcome)?.as_bytes())?;
    out.flush()?;
    Ok(())
}
pub(super) fn run(host: &Host, args: &[String]) -> R<()> {
    if matches!(args,[s] if s=="--help"||s=="-h") {
        println!("{HELP}");
        return Ok(());
    }
    match args.split_first() {
        Some((first, rest)) if first == "--write-target" => return files::write_target(host, rest),
        Some((first, rest)) if first == "--provision-host" => {
            return files::provision_host(host, rest)
        }
        _ => (),
    }
    run_job(host, args, &mut std::io::stdout())
}

fn run_job(host: &Host, args: &[String], out: &mut impl std::io::Write) -> R<()> {
    let admission = host.admission();
    let mut session = converge::Session::default();
    let result = (|| -> R<Option<(R<Ended>, Job)>> {
        let opts = parse(admission, args)?;
        if opts.converge {
            session.again = again(admission, args, &[])?;
        }
        match deploy(host, &opts, args, &mut session)? {
            Some(job) => Ok(Some((
                finish_with(host, |a| ended(a, &opts, args, &job)),
                job,
            ))),
            None => Ok(None),
        }
    })();
    let (error, read_receipt) = match result {
        Ok(None) => return Ok(()),
        Ok(Some((Ok(end), job))) => {
            finish_with(host, |a| write_ended(a, out, &end, Some(&job)))?;
            return end.error.map_or(Ok(()), |e| Err(e.into()));
        }
        Ok(Some((Err(error), job))) => (error, job.record.is_some().then_some(job.receipt)),
        Err(error) if session.reported => return Err(error),
        Err(error) => (error, None),
    };
    host.begin_compensation();
    let admission = host.admission();
    let message = td_alloc::format_in(admission, format_args!("{error}"))?;
    if args.iter().any(|arg| arg == "--converge-config") {
        converge::unreported(admission, out, &mut session, &message)?;
    } else if session.launched.is_some() {
        write_unknown(admission, out, read_receipt.as_deref(), &message, args)?;
    } else {
        let next = refused_next(admission, &message, args)?;
        let end = refused_end(admission, message, next);
        write_ended(admission, out, &end, None)?;
    }
    Err(error)
}

// Preparing the terminal report may exhaust the forward allowance before any output.
fn finish_with<T>(host: &Host, mut finish: impl FnMut(&td_alloc::Alloc) -> R<T>) -> R<T> {
    let admission = host.admission();
    match finish(admission) {
        Err(error) if allocation_error(&*error) => {
            host.begin_compensation();
            let cleanup = host.admission();
            if std::ptr::eq(admission, cleanup) {
                Err(error)
            } else {
                finish(cleanup)
            }
        }
        result => result,
    }
}

fn write_unknown(
    admission: &td_alloc::Alloc,
    out: &mut impl std::io::Write,
    receipt: Option<&str>,
    error: &str,
    args: &[String],
) -> R<()> {
    write_outcome(
        admission,
        out,
        &Outcome {
            result: "unknown",
            host_key: None,
            error: Some(error),
            details: &[("receipt", receipt.map(Detail::Text))],
            next: Some(Next {
                argv: Words::Carried(&["td-mta/deploy", "--recover"], args),
                needs: &[],
            }),
        },
    )
}

/// A job's outcome line: the shared fields, with the job's last status,
/// receipt path and, for retirement, its next time as details.
fn write_ended(
    admission: &td_alloc::Alloc,
    out: &mut impl std::io::Write,
    end: &Ended,
    job: Option<&Job>,
) -> R<()> {
    let record = job.and_then(|job| job.record.as_ref());
    let field = |k| record.and_then(|r| r.get(k));
    let receipt = job
        .filter(|job| job.record.is_some())
        .map(|job| Detail::Text(&job.receipt));
    let approve = end.approve.as_ref().map(|(argv, needs)| {
        Detail::Command(Next {
            argv: Words::Saved(argv),
            needs,
        })
    });
    let details = [
        (
            "status",
            field("status").and_then(Json::as_str).map(Detail::Text),
        ),
        (
            "journal_cap",
            field("journal_cap")
                .and_then(Json::as_str)
                .map(Detail::Text),
        ),
        ("free_space", field("free_space").map(Detail::Value)),
        ("receipt", receipt),
        ("not_before", end.not_before.map(Detail::Number)),
        ("approve", approve),
    ];
    write_outcome(
        admission,
        out,
        &Outcome {
            result: end.result,
            host_key: None,
            error: end.error.as_deref(),
            details: &details,
            next: end.next.as_ref().map(|argv| Next {
                argv: Words::Saved(argv),
                needs: &[],
            }),
        },
    )
}

/// Everything up to and including the job: refusals before it are the
/// caller's to report. A convergence reports its own end and gives None.
fn deploy(
    host: &Host,
    opts: &Options<'_>,
    args: &[String],
    state: &mut converge::Session,
) -> R<Option<Job>> {
    let admission = host.admission();
    let (local, target) = session(host, opts.config)?;
    let account = opts.account.unwrap_or(&target.jmap_account);
    local.login()?;
    // The host's own description names its build mirror and identity.
    let site = local.sudo(&["cat", "--", HOST_CONFIG]).map_err(|error| crate::common::command_error(error, "cannot read /var/lib/td-mta-operator/host.json over SSH and sudo: provision it with td-mta/deploy --provision-host (td-mta/PRODUCTION.md, \"Deploy target configuration\")"))?;
    let site = HostConfig::parse(admission, site.as_bytes())?;
    require_in(
        admission,
        site.host_name == target.host_name,
        "the host's host.json names another host than target.json's host_name",
    )?;
    let (tip, controller) = local.origin_revisions()?;
    let live = local.remote(&["readlink", "-f", "/opt/td-mta/bin/td-mta"])?;
    let live = live_path(&live)?;
    let selected = local.select(&tip, live, activation(opts))?;
    // An authorisation covers the revision it was given for, never one
    // main moved to since.
    require_in(
        admission,
        opts.revision.is_none_or(|r| r == selected),
        MOVED,
    )?;
    let tree = local.host.out(local.git().args([
        "rev-parse",
        &td_alloc::format_in(admission, format_args!("{selected}^{{tree}}"))?,
    ]))?;
    revision(&tree)?;
    if opts.rollback {
        println!(
            "{} current {live}: the controller rolls back to the release it replaced",
            site.host_name
        );
    } else {
        println!("{} current {live}, selected {selected}", site.host_name);
    }
    let live_server = if opts.binaries {
        Some(local.live_release()?)
    } else {
        None
    };
    let debian_minor = if opts.to_debian {
        Some(local.debian_release().map_err(|e| {
            fmt_in(admission, format_args!(
                "the retained Debian PostgreSQL did not report its release ({e}); once its tree is gone the server moves only between td closures"
            ))
            .map_or(e, Into::into)
        })?)
    } else {
        None
    };
    let policy = if opts.converge {
        Some(converge::policy(admission, &local, live)?)
    } else {
        None
    };
    // Before a build of up to hours, room for the first switch's
    // rehearsal. From a td closure the build may be the live one, which a
    // rerun only verifies, so that is measured once it is known. The
    // closure and GIN sizes come later; the controller measures again.
    if let Some((source, _)) = live_server.as_ref().filter(|_| !opts.to_debian) {
        if source == DEBIAN_SOURCE {
            local.free_space(crate::space::Job::Switch, crate::space::Sizes::default())?;
        }
    }
    let cache = child_in(admission, &local.root, ".td-build-cache")?;
    fs::create_dir_all(&cache)?;
    let scratch = td_fs::TempDir::new_in(&cache, "mta-deploy")?;
    let verdict = if selected != live && !opts.skip {
        Some(checks::verified(
            admission,
            &cache,
            scratch.path(),
            selected,
            &controller,
            || local.with_mail_source(scratch.path(), selected, |path| local.mail_checks(path)),
        )?)
    } else {
        None
    };
    let binary = local.artifact(scratch.path(), &controller)?;
    let closure = match &live_server {
        Some((_, live_minor)) if !opts.to_debian => {
            let live_minor = *live_minor;
            let built = local.closure(scratch.path())?;
            let server = built.first().ok_or("missing PostgreSQL output")?;
            let td_minor = postgres_minor(store_basename(&server.basename, "postgresql-x86-64")?)?;
            // Before anything reaches the host: the table covers the move.
            crate::postgres_minors::movable(live_minor, td_minor)?;
            // Before it reaches the host: room for it there, and for the
            // rehearsal of a move between td closures.
            if live_server
                .as_ref()
                .is_some_and(|(source, _)| source != DEBIAN_SOURCE && *source != server.basename)
            {
                local.free_space(crate::space::Job::Switch, crate::space::Sizes::default())?;
            }
            local.upload_space(&built)?;
            Some(built)
        }
        _ => None,
    };
    // A held fence keeps the services, and so public JMAP, down; a
    // rollback may be leaving a failing release.
    let before = if opts.recover || opts.refresh || opts.bench || opts.rehearse {
        None
    } else if opts.rollback || opts.restore {
        crate::common::optional(local.qualify_jmap(account, &target.jmap_url))?
    } else {
        Some(local.qualify_jmap(account, &target.jmap_url)?)
    };
    if selected != live {
        let key = local.key.to_str().ok_or("invalid SSH key path")?;
        let mirror = site.mirror(admission)?;
        let remote = fmt_in(
            admission,
            format_args!(
                "{}:{}",
                local.destination,
                mirror.to_str().ok_or("invalid source mirror")?
            ),
        )?;
        let mut parts = Vec::new();
        td_alloc::extend_from_slice_in(
            local.host.admission(),
            &mut parts,
            &[
                "ssh",
                "-T",
                "-oConnectTimeout=10",
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oIdentitiesOnly=yes",
            ],
        )?;
        for option in &local.ssh_options {
            td_alloc::push_in(local.host.admission(), &mut parts, option.as_str())?;
        }
        td_alloc::extend_from_slice_in(local.host.admission(), &mut parts, &["-i", key])?;
        let ssh = words(local.host.admission(), &parts)?;
        local.host.exec(
            local.git().env("GIT_SSH_COMMAND", ssh).args([
                "push",
                "--no-follow-tags",
                &remote,
                &fmt_in(
                    admission,
                    format_args!("{selected}:refs/td-mta-deploy/{selected}"),
                )?,
            ]),
            &[],
            Duration::from_secs(300),
            true,
        )?;
    }
    let job = local.sudo(&["mktemp", "-d", "/var/lib/td-mta-operator/deploy-XXXXXXXX"])?;
    let token = job
        .strip_prefix("/var/lib/td-mta-operator/deploy-")
        .ok_or("unexpected operator job")?;
    require(
        token.len() == 8 && token.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid operator job",
    )?;
    let (program, hash) = local.install(&binary, &controller, &job)?;
    for built in closure.iter() {
        for built in built {
            local.send_nar(built, &job)?;
        }
    }
    let policy_sha256 = match &policy {
        Some(policy) => {
            let hash = digest_reader_in(admission, &mut policy.as_slice())?;
            let destination = fmt_in(admission, format_args!("{job}/overrides.conf"))?;
            local.save_bytes(&destination, policy)?;
            require(
                local
                    .sudo(&["sha256sum", "--", &destination])?
                    .split_whitespace()
                    .next()
                    == Some(&hash),
                "uploaded configuration policy mismatch",
            )?;
            Some(hash)
        }
        None => None,
    };
    let mut spec = Json::Obj(Vec::new());
    for (k, v) in [
        ("previous", live),
        ("revision", selected),
        ("tree", &tree),
        ("controller", &controller),
        ("main", tip.as_str()),
        ("controller_sha256", &hash),
    ] {
        set_in(admission, &mut spec, k, Json::Str(owned_in(admission, v)?))?;
    }
    set_in(admission, &mut spec, "skip_tests", Json::Bool(opts.skip))?;
    if opts.retire {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "retire-rollback")?),
        )?;
        set_in(
            admission,
            &mut spec,
            crate::activate::RETIRE_ALL,
            Json::Bool(opts.all),
        )?;
    }
    if opts.recover {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "recover")?),
        )?;
    }
    if opts.rollback {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "rollback")?),
        )?;
    }
    if opts.restore {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "restore-shared-services")?),
        )?;
    }
    if opts.refresh {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "refresh-notifications")?),
        )?;
    }
    if opts.bench {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "tddb-bench")?),
        )?;
    }
    if opts.rehearse {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "tddb-rehearsal")?),
        )?;
    }
    set_in(
        admission,
        &mut spec,
        "irreversible",
        Json::Bool(opts.irreversible),
    )?;
    if let Some(target) = opts.schema_target {
        set_in(
            admission,
            &mut spec,
            "schema_target",
            integer(admission, target)?,
        )?;
    }
    if let Some(revision) = opts.revision {
        set_in(
            admission,
            &mut spec,
            "authorised_revision",
            Json::Str(owned_in(admission, revision)?),
        )?;
    }
    if let Some((source, live_minor)) = &live_server {
        // What the launcher read; the controller requires the same.
        set_in(
            admission,
            &mut spec,
            "postgres_launcher_minor",
            Json::Str(fmt_in(admission, format_args!("17.{live_minor}"))?),
        )?;
        set_in(
            admission,
            &mut spec,
            "postgres_launcher_source",
            Json::Str(owned_in(admission, source)?),
        )?;
    }
    if let Some(minor) = debian_minor {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "postgres-to-debian")?),
        )?;
        set_in(
            admission,
            &mut spec,
            "postgres_target_minor",
            Json::Str(fmt_in(admission, format_args!("17.{minor}"))?),
        )?;
    }
    if let Some(hash) = policy_sha256 {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "converge-config")?),
        )?;
        set_in(admission, &mut spec, "policy_sha256", Json::Str(hash))?;
        set_in(admission, &mut spec, "plan_only", Json::Bool(opts.plan))?;
        let expect = match opts.expect {
            Some(digest) => Json::Str(owned_in(admission, digest)?),
            None => Json::Null,
        };
        set_in(admission, &mut spec, "expect_digest", expect)?;
    }
    if let Some(built) = &closure {
        set_in(
            admission,
            &mut spec,
            "mode",
            Json::Str(owned_in(admission, "postgres-binaries")?),
        )?;
        let mut entries = Vec::new();
        for item in built {
            let mut entry = Json::Obj(Vec::new());
            set_in(
                admission,
                &mut entry,
                "basename",
                Json::Str(owned_in(admission, &item.basename)?),
            )?;
            set_in(
                admission,
                &mut entry,
                "nar_sha256",
                Json::Str(owned_in(admission, &item.sha256)?),
            )?;
            td_alloc::push_in(admission, &mut entries, entry)?;
        }
        set_in(admission, &mut spec, "closure", Json::Arr(entries))?;
    }
    set_in(
        admission,
        &mut spec,
        "budget",
        integer(admission, opts.budget)?,
    )?;
    set_in(
        admission,
        &mut spec,
        "verdict",
        verdict.map_or(Json::Null, Json::Str),
    )?;
    local.save(&fmt_in(admission, format_args!("{job}/job.json"))?, &spec)?;
    let receipt = fmt_in(admission, format_args!("{job}/receipt.json"))?;
    println!("Production receipt: {receipt}");
    let probe_path = fmt_in(admission, format_args!("{job}/public-jmap.json"))?;
    let mut probe = Json::Obj(Vec::new());
    for (k, v) in [
        ("check", "authenticated public JMAP Mailbox/get"),
        ("revision", selected),
        ("job", "pending"),
        ("after_result", "pending"),
    ] {
        set_in(admission, &mut probe, k, Json::Str(owned_in(admission, v)?))?;
    }
    set_in(
        admission,
        &mut probe,
        "before",
        before
            .map(|time| timestamp(admission, time))
            .transpose()?
            .unwrap_or(Json::Null),
    )?;
    local.save(&probe_path, &probe)?;
    let unit = fmt_in(admission, format_args!("--unit=td-mta-deploy-{token}"))?;
    let launch = converge::Launch {
        receipt: owned_in(admission, &receipt)?,
        unit: fmt_in(admission, format_args!("td-mta-deploy-{token}"))?,
    };
    let working = fmt_in(admission, format_args!("--property=WorkingDirectory={job}"))?;
    let mut child = local
        .ssh(&[
            "sudo",
            "-n",
            "systemd-run",
            "--wait",
            "--collect",
            "--quiet",
            &unit,
            "--property=UMask=0077",
            "--property=TimeoutStopSec=360",
            "--property=KillMode=mixed",
            &working,
            &program,
            if opts.to_debian {
                "--postgres-to-debian"
            } else if opts.binaries {
                "--postgres-binaries"
            } else if opts.retire {
                "--retire-rollback"
            } else if opts.recover {
                "--recover"
            } else if opts.rollback {
                "--rollback"
            } else if opts.converge {
                "--converge-config"
            } else if opts.restore {
                "--restore-shared-services"
            } else if opts.refresh {
                "--refresh-notifications"
            } else if opts.bench {
                "--td-db-bench"
            } else if opts.rehearse {
                "--td-db-rehearsal"
            } else {
                "--activate"
            },
        ])?
        .stdin(Stdio::null())
        .spawn()?;
    state.launched = Some(launch);
    let status = child.wait()?;
    let exit = status.code();
    let post = if opts.refresh || opts.bench || opts.rehearse {
        None
    } else {
        match local.qualify_jmap(account, &target.jmap_url) {
            Err(error) if allocation_error(&*error) => return Err(error),
            result => Some(result),
        }
    };
    let passed = post.as_ref().map(Result::is_ok);
    let saved = (|| -> R<()> {
        let job = match exit {
            Some(255) | None => "unknown",
            Some(0) => "succeeded",
            Some(_) => "failed",
        };
        set_in(
            admission,
            &mut probe,
            "job",
            Json::Str(owned_in(admission, job)?),
        )?;
        if let Some(post) = passed {
            set_in(
                admission,
                &mut probe,
                "after",
                timestamp(admission, now()?)?,
            )?;
            let after = if post { "passed" } else { "failed" };
            set_in(
                admission,
                &mut probe,
                "after_result",
                Json::Str(owned_in(admission, after)?),
            )?;
        }
        local.save(&probe_path, &probe)
    })();
    let save_error = match saved {
        Err(error) if allocation_error(&*error) && opts.converge => {
            host.begin_compensation();
            Some(error)
        }
        Err(error) if allocation_error(&*error) => return Err(error),
        Err(error) => {
            eprintln!("td-mta-deploy: the public check record was not saved: {error}");
            None
        }
        Ok(()) => None,
    };
    let admission = host.admission();
    if opts.converge {
        let printed = optional(local.sudo(&["cat", &receipt]))?;
        if let Some(printed) = &printed {
            println!("{printed}");
        }
        // Absent, as opposed to unreadable, when `test -e` says so.
        let missing = printed.is_none()
            && optional(local.remote_status(&["sudo", "-n", "test", "-e", &receipt]))?.flatten()
                == Some(1);
        // A job refused before its receipt records why beside it.
        let refusal = if missing {
            local
                .read_record(&fmt_in(admission, format_args!("{job}/refusal.json"))?)?
                .and_then(|record| {
                    record
                        .get("error")
                        .and_then(Json::as_str)
                        .map(|s| owned_in(admission, s))
                })
                .transpose()?
        } else {
            None
        };
        let receipt = match (&printed, &refusal) {
            (Some(text), _) => converge::Receipt::Text(text),
            (None, Some(error)) => converge::Receipt::Refused(error),
            (None, None) if missing => converge::Receipt::Missing,
            (None, None) => converge::Receipt::Unreadable,
        };
        // A signal or a lost connection: the detached job may still run.
        let job = if matches!(status.code(), Some(255) | None) {
            converge::Job::Lost
        } else if status.success() {
            converge::Job::Succeeded
        } else {
            converge::Job::Failed
        };
        return converge::finish(
            admission,
            &mut std::io::stdout().lock(),
            state,
            receipt,
            job,
            converge::PublicCheck {
                checked: post.ok_or("a convergence requires its public check")?,
                save_error,
            },
            args,
        )
        .map(|()| None);
    }
    // The job ran: nothing from here may end the command without its
    // outcome, so what cannot be read is reported as not known.
    let fence = match optional(local.remote_status(&["sudo", "-n", "test", "-e", FENCE]))?.flatten()
    {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    };
    let mut record = local.read_record(&receipt)?;
    let mut receipt = receipt;
    if record.is_none() {
        let refusal = fmt_in(admission, format_args!("{job}/refusal.json"))?;
        record = local.read_record(&refusal)?;
        if record.is_some() {
            receipt = refusal;
        }
    }
    if let Some(record) = &record {
        println!("{record}");
    }

    Ok(Some(Job {
        receipt,
        record,
        exit,
        fence,
        post: passed,
    }))
}

/// How a job ended, as the launcher saw it.
struct Job {
    receipt: String,
    record: Option<Json>,
    /// The remote command's exit code; ssh's 255 is its own failure.
    exit: Option<i32>,
    /// Whether the deployment fence was held afterwards, if known.
    fence: Option<bool>,
    /// The public JMAP check after the job, when one was made.
    post: Option<bool>,
}

/// A job's outcome: what happened and the command that follows.
struct Ended {
    result: &'static str,
    error: Option<String>,
    next: Option<Vec<String>>,
    /// A command that takes a decision `next` never takes for an agent,
    /// and the decisions it takes.
    approve: Option<(Vec<String>, Vec<&'static str>)>,
    not_before: Option<u64>,
}

/// The flags that each take a decision an agent takes only on purpose,
/// and the name `needs` gives that decision.
const DECISIONS: &[(&str, &str)] = &[
    ("--irreversible", "irreversible-approval"),
    ("--skip-tests", "skip-tests-approval"),
    ("--all", "early-retire-approval"),
];

/// `end` with a `next` that takes a decision moved to `approve`: what
/// follows is never a decision an agent takes by following it.
fn held(admission: &td_alloc::Alloc, mut end: Ended) -> Ended {
    let Some(argv) = end.next.take() else {
        return end;
    };
    let mut needs = Vec::new();
    for (flag, decision) in DECISIONS {
        if argv.iter().any(|word| word == flag)
            && td_alloc::push_in(admission, &mut needs, *decision).is_err()
        {
            // Without room to name the decision, offer no command at all.
            return end;
        }
    }
    if needs.is_empty() {
        end.next = Some(argv);
    } else {
        end.approve = Some((argv, needs));
    }
    end
}

/// `td-mta/deploy`, `flags`, and the options this run was given that
/// every mode shares.
fn command(
    admission: &td_alloc::Alloc,
    opts: &Options<'_>,
    flags: &str,
    count: usize,
) -> R<Vec<String>> {
    let config = opts.config.into_iter().flat_map(|path| ["--config", path]);
    let account = opts
        .account
        .into_iter()
        .flat_map(|name| ["--jmap-account", name]);
    let capacity =
        count + 2 * (usize::from(opts.config.is_some()) + usize::from(opts.account.is_some()));
    deploy_argv(
        admission,
        capacity,
        flags
            .split_ascii_whitespace()
            .take(count)
            .chain(config)
            .chain(account),
    )
}

fn deploy_argv<'a>(
    admission: &td_alloc::Alloc,
    count: usize,
    words: impl Iterator<Item = &'a str>,
) -> R<Vec<String>> {
    let mut argv = td_alloc::with_capacity_in(admission, count.saturating_add(1))?;
    for word in std::iter::once("td-mta/deploy").chain(words) {
        td_alloc::push_in(admission, &mut argv, td_alloc::string_in(admission, word)?)?;
    }
    Ok(argv)
}

/// Whether `opts` deploys a release: no other mode is named.
fn activation(opts: &Options<'_>) -> bool {
    !(opts.binaries
        || opts.retire
        || opts.recover
        || opts.rollback
        || opts.restore
        || opts.refresh
        || opts.bench
        || opts.rehearse
        || opts.converge)
}

/// This run's own command again, with `extra` after its arguments.
fn again(admission: &td_alloc::Alloc, args: &[String], extra: &[&str]) -> R<Vec<String>> {
    deploy_argv(
        admission,
        args.len().saturating_add(extra.len()),
        args.iter().map(String::as_str).chain(extra.iter().copied()),
    )
}

/// The end of a run refused before its job, naming `next`.
fn refused_end(admission: &td_alloc::Alloc, error: String, next: Option<Vec<String>>) -> Ended {
    held(
        admission,
        Ended {
            result: "refused",
            next,
            error: Some(error),
            approve: None,
            not_before: None,
        },
    )
}

/// What follows a refusal before any job: after main moved past an
/// authorised revision, the run without the authorisation, which finds
/// what the new one migrates; otherwise nothing.
fn refused_next(
    admission: &td_alloc::Alloc,
    message: &str,
    args: &[String],
) -> R<Option<Vec<String>>> {
    if message == MOVED {
        Ok(Some(deploy_argv(
            admission,
            unauthorised(args).count(),
            unauthorised(args),
        )?))
    } else {
        Ok(None)
    }
}

/// The schema version and revision the controller's migration refusal
/// names, in the order `activate::migrates` writes them.
fn migration(error: &str) -> Option<(&str, &str)> {
    let (_, flags) = error.rsplit_once("run td-mta/deploy --irreversible --schema-target ")?;
    let (target, revision) = flags.split_once(" --revision ")?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let hex = revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (digits(target) && hex).then_some((target, revision))
}

/// Skip the migration's approval and its two values. A value belonging to
/// another option survives even when it is spelled like an approval flag.
fn unauthorised(args: &[String]) -> impl Iterator<Item = &str> {
    let mut words = args.iter().map(String::as_str);
    let mut keep_value = false;
    std::iter::from_fn(move || loop {
        let word = words.next()?;
        if keep_value {
            keep_value = false;
            return Some(word);
        }
        match word {
            "--irreversible" => {}
            "--schema-target" | "--revision" => {
                words.next();
            }
            "--config" | "--jmap-account" | "--window-seconds" => {
                keep_value = true;
                return Some(word);
            }
            _ => return Some(word),
        }
    })
}

/// The flags of the command a refusal names in its `run td-mta/deploy
/// --FLAG [VALUE]...`, up to the first word that is neither.
fn named(error: &str) -> Option<(&str, usize)> {
    let (_, rest) = error.split_once("run td-mta/deploy ")?;
    let mut count = 0;
    for word in rest.split_ascii_whitespace() {
        if word == "--irreversible" {
            return None;
        }
        if !(word.starts_with("--") || (count != 0 && word.bytes().all(|b| b.is_ascii_digit()))) {
            break;
        }
        count += 1;
    }
    (count != 0).then_some((rest, count))
}

/// What `job`'s end says: its receipt's error and fields, the fence, the
/// exit code and the public check after it. `args` repeats this run.
fn ended(admission: &td_alloc::Alloc, opts: &Options<'_>, args: &[String], job: &Job) -> R<Ended> {
    let text = |key| {
        job.record
            .as_ref()
            .and_then(|r| r.get(key))
            .and_then(Json::as_str)
    };
    let not_before = job
        .record
        .as_ref()
        .and_then(|r| r.get("rollback_retire_not_before"))
        .and_then(Json::as_u64);
    let error = match text("error") {
        Some(e) => Some(td_alloc::string_in(admission, e)?),
        None => None,
    };
    let recover = || command(admission, opts, "--recover", 1);
    let unknown = |why: &str| -> R<Ended> {
        Ok(Ended {
            result: "unknown",
            error: Some(td_alloc::string_in(admission, why)?),
            next: Some(recover()?),
            approve: None,
            not_before: None,
        })
    };
    // A fence recovery refuses by its kind is not one a rerun finishes.
    let unrecoverable = error.as_deref() == Some(crate::activate::NO_FENCE);
    // What a finished job leaves to do: the switch it kept the Debian
    // tree for, or the retirement still to come.
    let finished = || -> R<Option<Vec<String>>> {
        Ok(if text("debian_tree_kept").is_some() {
            Some(command(admission, opts, "--postgres-binaries", 1)?)
        } else if not_before.is_some() {
            Some(again(admission, args, &[])?)
        } else {
            None
        })
    };
    let end = match (job.exit, job.fence) {
        (None | Some(255), _) => unknown(
            "the SSH connection ended before the job reported: --recover finishes it once it stops",
        )?,
        // Whether to roll back is the operator's decision, not a step.
        (Some(0), _) if job.post == Some(false) && activation(opts) => Ended {
            result: "check-failed",
            error: Some(td_alloc::string_in(admission,
                "the deployment finished but the public JMAP check after it failed: if the failure persists, td-mta/deploy --rollback returns to the release before the live one",
            )?),
            next: None,
            approve: None,
            not_before: None,
        },
        (Some(0), _) if job.post == Some(false) => Ended {
            result: "check-failed",
            error: Some(td_alloc::string_in(admission,
                "the job finished but the public JMAP check after it failed",
            )?),
            next: finished()?,
            approve: None,
            not_before,
        },
        (Some(0), _) => Ended {
            result: "succeeded",
            error: None,
            next: finished()?,
            approve: None,
            not_before,
        },
        // Another job holds the host: this one changed nothing.
        (Some(_), _) if error.as_deref() == Some(crate::LOCKED) => Ended {
            result: "busy",
            error,
            next: Some(again(admission, args, &[])?),
            approve: None,
            not_before: None,
        },
        (Some(_), Some(true)) => Ended {
            result: "failed",
            error: Some(error.map_or_else(|| td_alloc::string_in(admission, "the job failed"), Ok)?),
            next: if unrecoverable {
                None
            } else {
                Some(recover()?)
            },
            approve: None,
            not_before: None,
        },
        (Some(_), None) => unknown(
            "the job failed and whether it left the deployment fence could not be read: --recover finishes it if it did",
        )?,
        (Some(_), _) => {
            let (result, next) = match error.as_deref() {
                Some(e) if e.starts_with(crate::activate::MIGRATES) => (
                    "refused-irreversible",
                    match migration(e) {
                        Some((target, revision)) => Some(deploy_argv(admission, unauthorised(args).count().saturating_add(5), unauthorised(args).chain(["--irreversible", "--schema-target", target, "--revision", revision]))?),
                        None => None,
                    },
                ),
                Some(crate::activate::INSIDE_WINDOW) => ("deferred", Some(again(admission, args, &[])?)),
                Some(e) if e.starts_with(crate::activate::NO_BACKUP) => {
                    ("deferred", Some(again(admission, args, &[])?))
                }
                Some(e) => match named(e) {
                    Some((flags, count)) if !(unrecoverable || opts.recover && count == 1 && flags.split_ascii_whitespace().next() == Some("--recover")) => {
                        ("failed", Some(command(admission, opts, flags, count)?))
                    }
                    _ => ("failed", None),
                },
                None => ("failed", None),
            };
            Ended {
                result,
                error: Some(error.map_or_else(
                    || td_alloc::string_in(admission, "the job failed before it wrote a record: see the host's journal for its unit"),
                    Ok,
                )?),
                next,
                approve: None,
                not_before: if result == "deferred" {
                    not_before
                } else {
                    None
                },
            }
        }
    };
    // An early retirement the controller did not run as one removed
    // less than was asked.
    if opts.all && end.result == "succeeded" && text(crate::activate::RETIRE_MODE) != Some("all") {
        return Ok(Ended {
            result: "failed",
            error: Some(td_alloc::string_in(admission, NOT_EARLY)?),
            next: None,
            approve: None,
            not_before: None,
        });
    }
    Ok(held(admission, end))
}

#[cfg(test)]
#[path = "tests/launcher.rs"]
mod tests;
