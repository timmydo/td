//! The rehearsal job: a fresh verified base backup restored to a scratch
//! PostgreSQL in a private network namespace, then converted, imported,
//! verified and compared there by the td-db tools, each step timed and
//! the sizes and free space recorded. The copy is td-db scratch, never
//! rollback material, and goes afterwards whatever happens; the primary
//! supplies read-only checks, settings and the base backup.
use super::*;
use crate::common::random_hex_in;
use crate::space::du_bytes;
use crate::tddb::rehearsal::{self, Layout, Rehearsal, Runner};

/// How the rehearsal reaches its tools and the scratch copy.
struct Scratch<'a, 'h> {
    sandbox: &'a Sandbox<'h>,
    host: &'h Host,
    tools: &'a Path,
    work: &'a Path,
    /// The copy's socket directory, as root reaches it.
    socket: &'a Path,
    /// The rehearsal's directory on the recovery volume.
    scratch: &'a Path,
}

impl Runner for Scratch<'_, '_> {
    fn tool(
        &mut self,
        step: &str,
        program: &str,
        args: &[&OsStr],
        limit: u64,
        timeout: Duration,
    ) -> R<String> {
        let program = child_in(self.host.admission(), self.tools, program)?;
        self.sandbox.run(step, &program, args, limit, timeout)
    }

    /// As root, through the copy's peer rule for its superuser.
    fn dump(&mut self, out: &Path, limit: u64) -> R<()> {
        let admission = self.host.admission();
        let path = child_in(admission, self.work, "tddb-dump.log")?;
        let log = create_file(&path, 0o600)?;
        let dumped = self.host.run_to(
            self.host
                .cmd("prlimit")
                .arg(fmt_in(admission, format_args!("--fsize={limit}"))?)
                .arg("--")
                .arg(self.host.tool("pg_dump")?)
                .args(["--format=custom", "-w", "-h"])
                .arg(self.socket)
                .args(["-p", "35432", "-U", "setup_admin", "-d", "td_mta", "-f"])
                .arg(out),
            Duration::from_secs(7200),
            &log,
            Some(&log),
        );
        let Err(error) = dumped else {
            return Ok(());
        };
        let text = log_text(self.host, &path);
        let last = match &text {
            Ok(text) => last_line(text),
            Err(_) => "its log is unreadable",
        };
        Err(fmt_in(
            admission,
            format_args!("td-db step dump failed ({error}; tddb-dump.log): {last}"),
        )?
        .into())
    }

    fn free(&mut self) -> R<u64> {
        free_bytes_in(self.host, self.scratch)
    }
}

/// The allocated size of `path` by `du`.
fn allocated(host: &Host, path: &Path) -> R<u64> {
    du_bytes(&host.out(host.cmd("du").args(["-s", "-x", "-B1", "--"]).arg(path))?)
}

impl Deployment<'_> {
    pub(in crate::activate) fn tddb_rehearsal(&mut self) -> R<()> {
        self.tddb_preflight()?;
        self.check_source()?;
        crate::physical::recovery_volume(self.host.admission())?;
        let admission = self.host.admission();
        let (data, wal) = space::data_sizes(admission, &measuring(self.host))?;
        // Before the tools' build, so a recovery volume without room
        // for the copy refuses without building.
        self.free_space(
            space::Job::Rehearsal,
            space::Sizes {
                data,
                wal,
                ..space::Sizes::default()
            },
        )?;
        let tools = self.tddb_tools()?;
        let admission = self.host.admission();
        let volume = Path::new(crate::physical::VOLUME);
        let mut free = Json::Obj(Vec::new());
        for (key, path) in [
            ("recovery_volume", volume),
            ("data_directory", Path::new(crate::physical::PGDATA)),
        ] {
            let mut row = Json::Obj(Vec::new());
            let mount = mount_of(self.host, path)?;
            set_in(admission, &mut row, "mount", Json::Str(mount))?;
            let available = free_bytes_in(self.host, path)?;
            set_in(
                admission,
                &mut row,
                "before",
                tddb::number(admission, available)?,
            )?;
            set_in(admission, &mut free, key, row)?;
        }
        let mut report = Rehearsal {
            postgres_data: data,
            postgres_wal: wal,
            ..Rehearsal::default()
        };
        let result = self.tddb_copy(&tools, &mut report);
        if result.is_err() {
            self.host.begin_compensation();
        }
        let admission = self.host.admission();
        let recorded = (|| -> R<()> {
            for (key, path) in [
                ("recovery_volume", volume),
                ("data_directory", Path::new(crate::physical::PGDATA)),
            ] {
                let available = free_bytes_in(self.host, path)?;
                let row = free.get_mut(key).ok_or("free space record")?;
                set_in(admission, row, "after", tddb::number(admission, available)?)?;
                if key == "recovery_volume" && !report.steps.is_empty() {
                    set_in(
                        admission,
                        row,
                        "least",
                        tddb::number(admission, report.least_free)?,
                    )?;
                }
            }
            self.retain([("tddb_free", free)])
        })();
        after_recovery(
            admission,
            result,
            recorded,
            "recording the rehearsal's free space",
        )?;
        self.event("td-db rehearsal verified")?;
        Ok(())
    }

    fn tddb_progress(&mut self, report: &Rehearsal) -> R<()> {
        let (steps, sizes) = report.json(self.host.admission())?;
        self.retain([("tddb_steps", steps), ("tddb_sizes", sizes)])
    }

    /// The base backup and the scratch copy, the rehearsal's steps on
    /// it, and their removal, recorded in `report` as they go.
    fn tddb_copy(&mut self, tools: &Path, report: &mut Rehearsal) -> R<()> {
        let mut copy = Recovery::scratch(self.host, &mut self.record, "tddb_scratch")?;
        let result = (|| -> R<()> {
            let admission = self.host.admission();
            let at = rehearsal::paths(admission, &copy.work, &copy.runtime)?;
            durable(admission, &self.receipt, &self.record)?;
            let start = Instant::now();
            copy.base_backup(self)?;
            report.base_backup = allocated(self.host, &child_in(admission, &copy.work, "base")?)?;
            report.step(
                admission,
                "base backup",
                start,
                free_bytes_in(self.host, &copy.work)?,
            )?;
            self.tddb_progress(report)?;

            let start = Instant::now();
            copy.start_scratch(self, rehearsal::SCRATCH_PGDATA, rehearsal::HBA)?;
            let short = Duration::from_secs(10);
            let unit = owned_in(
                admission,
                copy.unit_name().ok_or("scratch PostgreSQL unit")?,
            )?;
            self.wait(90, "scratch PostgreSQL startup", || {
                let state = unit_state(self.host, &unit)?;
                if !running(&state) {
                    return Err(fmt_in(
                        self.host.admission(),
                        format_args!(
                            "the scratch PostgreSQL stopped ({state}; journalctl -u {unit})"
                        ),
                    )?
                    .into());
                }
                copy.scratch_ready(self.host, short)
            })?;
            require(
                copy.superuser(self.host, "td_mta", "SELECT pg_is_in_recovery()", short)? == "f",
                "writable scratch copy",
            )?;
            let password = random_hex_in(admission, 16)?;
            copy.superuser(
                self.host,
                "td_mta",
                &rehearsal::login_sql(admission, &password)?,
                short,
            )?;
            copy.config_file(self.host, rehearsal::PASSWORD_FILE, password.as_bytes())?;
            service_dir(self.host, &at.scratch)?;
            // A mountpoint: the unit sees its source's mode over it.
            fs::DirBuilder::new().mode(0o700).create(&at.target)?;
            report.step(
                admission,
                "scratch PostgreSQL",
                start,
                free_bytes_in(self.host, &copy.work)?,
            )?;
            self.tddb_progress(report)?;

            let mut binds = Vec::new();
            td_alloc::push_in(
                admission,
                &mut binds,
                (
                    owned_path(admission, &at.scratch)?,
                    owned_path(admission, &at.target)?,
                ),
            )?;
            let sandbox = Sandbox::new(self, binds)?;
            let work = owned_path(admission, &self.work)?;
            let mut runner = Scratch {
                sandbox: &sandbox,
                host: self.host,
                tools,
                work: &work,
                socket: &at.socket_dir,
                scratch: &at.scratch,
            };
            let layout = Layout {
                scratch: &at.scratch,
                tools: &at.target,
                socket: &at.socket,
                password: &at.password,
            };
            rehearsal::rehearse(admission, &mut runner, &layout, report, &mut |r| {
                self.tddb_progress(r)
            })
        })();
        if result.is_err() {
            self.host.begin_compensation();
        }
        let start = Instant::now();
        let removed = copy.close(self).and_then(|()| copy.discard());
        if removed.is_err() {
            if result.is_ok() {
                self.host.begin_compensation();
            }
            return after_recovery(
                self.host.admission(),
                result,
                removed,
                "removing the scratch copy",
            );
        }
        let recorded = (|| -> R<()> {
            let admission = self.host.admission();
            let free = free_bytes_in(self.host, Path::new(crate::physical::VOLUME))?;
            report.step(admission, "cleanup", start, free)?;
            self.tddb_progress(report)
        })();
        after_recovery(
            self.host.admission(),
            result,
            recorded,
            "recording scratch cleanup",
        )
    }
}
