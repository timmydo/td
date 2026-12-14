//! Private online base backup, named recovery point and migration rehearsal.
use crate::activate::Deployment;
use crate::common::{
    child_in, digest_in, durable, fmt_in, owned_in, private_dir_in, random_hex_in, require, set_in,
    Host, DEBIAN_POSTGRES,
};
use crate::{isolation, service_database, R};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_json::Json;

#[path = "physical_receiver.rs"]
mod receiver;
use receiver::Receiver;

pub(super) const MAIL: &str = "/var/lib/td-mta/mail";
pub(super) const PGDATA: &str = "/var/lib/td-mta/mail/postgres";
pub(super) const CONTROL: &str = "/var/lib/td-mta-operator/physical-backup";
pub(super) const SYSTEM: &str = "7698635942461075926";
pub(super) const SOCKET_DIR: &str = "/var/lib/td-mta-postgres";
pub(super) const PG_DROPIN: &str =
    "/etc/systemd/system/td-mta-postgres.service.d/90-td-mta-socket.conf";
pub(super) const VOLUME: &str = "/data/td-mta-physical-recovery";
pub(super) const GIB: u64 = 1024 * 1024 * 1024;
/// The td-db jobs' scratch on the recovery volume: never rollback
/// material (`material_name` takes only `deploy-`), and stale once the
/// job that made it has ended.
pub(super) const SCRATCH: &str = "tddb-";
/// A job's own td-db scratch directory inside its job directory.
pub(super) const JOB_SCRATCH: &str = "tddb";
/// A td-db job's runtime directory in /run, apart from recovery copies':
/// this and 24 hex digits.
pub(super) const RUN_SCRATCH: &str = "td-mta-tddb-";

const SETTINGS: &str = "SELECT current_setting('wal_level') IN ('replica','logical'),
    current_setting('full_page_writes'),current_setting('synchronous_standby_names')='',
    current_setting('max_wal_senders')::int-(SELECT count(*) FROM pg_stat_replication)>=3,
    NOT EXISTS (SELECT FROM pg_tablespace WHERE spcname NOT IN ('pg_default','pg_global')),
    NOT EXISTS (SELECT FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
                WHERE n.nspname='td_mta' AND c.relpersistence<>'p'),
    NOT EXISTS (SELECT FROM pg_database WHERE NOT datistemplate AND datname NOT IN ('td_mta','postgres'))";

pub(super) struct Recovery {
    pub(super) work: PathBuf,
    pub(super) runtime: PathBuf,
    point: String,
    receipt: Json,
    timeline: u32,
    start_lsn: u64,
    receiver: Option<Receiver>,
    unit: Option<String>,
    holder: Option<String>,
}

fn private_subdir(path: &Path) -> R<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) fn check_no_links(root: &Path) -> R<()> {
    require(
        fs::symlink_metadata(root)?.is_dir(),
        "external PostgreSQL data directory",
    )?;
    for item in fs::read_dir(root)? {
        let item = item?;
        let kind = item.file_type()?;
        require(!kind.is_symlink(), "external PostgreSQL data pathname")?;
        if kind.is_dir() {
            check_no_links(&item.path())?;
        }
    }
    Ok(())
}

fn is_hex(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

fn parse_lsn(lsn: &str) -> R<u64> {
    let (hi, lo) = lsn.split_once('/').ok_or("invalid recovery LSN")?;
    require(
        hi.len() <= 8 && lo.len() <= 8 && is_hex(hi) && is_hex(lo),
        "invalid recovery LSN",
    )?;
    Ok((u64::from(u32::from_str_radix(hi, 16)?) << 32) | u64::from(u32::from_str_radix(lo, 16)?))
}

fn parse_segment(name: &str) -> R<(u32, u32, u32)> {
    require(name.len() == 24 && is_hex(name), "invalid WAL segment")?;
    let (a, tail) = name.split_at(8);
    let (b, c) = tail.split_at(8);
    Ok((
        u32::from_str_radix(a, 16)?,
        u32::from_str_radix(b, 16)?,
        u32::from_str_radix(c, 16)?,
    ))
}

fn check_continuity(
    admission: &td_alloc::Alloc,
    wal: &Path,
    timeline: u32,
    start: u64,
    segment: &str,
    size: u64,
) -> R<()> {
    require(
        (1024 * 1024..=GIB).contains(&size) && size.is_power_of_two(),
        "invalid WAL segment size",
    )?;
    let (last_timeline, log, part) = parse_segment(segment)?;
    let per = (1u64 << 32) / size;
    require(
        last_timeline == timeline && u64::from(part) < per,
        "invalid WAL segment timeline or offset",
    )?;
    let last = u64::from(log) * per + u64::from(part);
    let first = start / size;
    require(
        last.checked_sub(first).is_some_and(|n| n <= GIB / size),
        "archive continuity range",
    )?;
    let mut segment_name = [0; 24];
    for i in first..=last {
        let name = td_alloc::format_into(
            &mut segment_name,
            format_args!("{timeline:08X}{:08X}{:08X}", i / per, i % per),
        )?;
        let meta = fs::symlink_metadata(child_in(admission, wal, name)?)?;
        require(
            meta.is_file() && meta.len() == size,
            "incomplete WAL archive",
        )?;
    }
    Ok(())
}

fn manifest_tokens(bytes: &[u8]) -> R<usize> {
    use td_json::scan::{Event, Scanner};
    let mut scanner = Scanner::new(bytes.len() as u64, td_json::MAX_DEPTH)?;
    let mut rest = bytes;
    let mut count = 0usize;
    loop {
        let step = scanner.poll(rest, true)?;
        if matches!(step.event, Some(Event::Start { .. } | Event::KeyStart)) {
            count = count.checked_add(1).ok_or(td_alloc::Error)?;
        }
        if step.complete {
            return Ok(count);
        }
        rest = rest.get(step.consumed..).ok_or("invalid backup manifest")?;
    }
}

fn read_manifest(
    admission: &td_alloc::Alloc,
    path: &Path,
    source: &str,
    timeline: u32,
    receipt: &Json,
) -> R<(Json, u64)> {
    use std::io::Read;
    use td_json::arena::{self, ParseLimits, Token};
    // pg_verifybackup checks file integrity. Independently pin the cluster and
    // timeline before accepting this manifest as the WAL continuity boundary.
    let (mut file, meta) = td_fs::open_real_file(path, "backup manifest")?;
    let len = usize::try_from(meta.len())?;
    // Arena offsets reserve u32::MAX as their absent-token sentinel.
    require(
        len < u32::MAX as usize,
        "backup manifest exceeds JSON arena offsets",
    )?;
    let mut bytes = td_alloc::filled_vec(admission, len, 0)?;
    file.read_exact(&mut bytes)?;
    require(
        file.read(&mut [0])? == 0,
        "backup manifest grew while reading",
    )?;
    let count = manifest_tokens(&bytes)?;
    let digest = crate::common::digest_reader_in(admission, &mut bytes.as_slice())?;
    let mut tokens = td_alloc::filled_vec(admission, count, Token::EMPTY)?;
    let doc = arena::parse(
        &mut bytes,
        &mut tokens,
        ParseLimits {
            max_bytes: len,
            max_tokens: count,
            max_depth: td_json::MAX_DEPTH,
        },
    )?;
    let manifest = doc.root();
    require(
        manifest
            .get("System-Identifier")
            .and_then(|v| v.as_number()?.parse::<u64>().ok())
            == Some(source.parse()?),
        "backup source identity",
    )?;
    let mut ranges = manifest
        .get("WAL-Ranges")
        .and_then(|v| v.as_array())
        .ok_or("missing backup WAL range")?;
    require(ranges.len() == 1, "backup WAL range count")?;
    let range = ranges.next().ok_or("missing backup WAL range")?;
    require(
        range
            .get("Timeline")
            .and_then(|v| v.as_number()?.parse::<u64>().ok())
            == Some(u64::from(timeline)),
        "backup WAL timeline",
    )?;
    let start = parse_lsn(
        range
            .get("Start-LSN")
            .and_then(|v| v.as_str())
            .ok_or("missing WAL range start")?,
    )?;
    let range = crate::owned_value(admission, range)?;
    drop(tokens);
    drop(bytes);
    let mut next = crate::common::copy_json_in(admission, receipt)?;
    set_in(
        admission,
        &mut next,
        "system_identifier",
        Json::Str(owned_in(admission, source)?),
    )?;
    set_in(
        admission,
        &mut next,
        "timeline",
        Json::Str(fmt_in(admission, format_args!("{timeline}"))?),
    )?;
    set_in(admission, &mut next, "manifest_sha256", Json::Str(digest))?;
    set_in(admission, &mut next, "wal_range", range)?;
    Ok((next, start))
}

/// The recovery volume is a private root directory on another device
/// than the live cluster's.
pub(super) fn recovery_volume(admission: &td_alloc::Alloc) -> R<()> {
    let meta = match fs::symlink_metadata(VOLUME) {
        Ok(meta) => meta,
        Err(e) => {
            return Err(fmt_in(
                admission,
                format_args!("private recovery mount {VOLUME}: {e}"),
            )?
            .into())
        }
    };
    require(
        meta.is_dir()
            && meta.uid() == 0
            && meta.dev() != fs::metadata(PGDATA)?.dev()
            && meta.mode() & 0o777 == 0o700,
        "private recovery mount",
    )
}

fn streaming_cmdline(mut file: impl io::Read) -> R<bool> {
    let mut buf = [0; 512];
    let mut kept = 0;
    let (mut sender, mut streaming) = (false, false);
    loop {
        let n = file.read(buf.get_mut(kept..).ok_or("command line buffer")?)?;
        if n == 0 {
            return Ok(false);
        }
        let end = kept + n;
        let bytes = buf.get(..end).ok_or("command line length")?;
        sender |= bytes.windows(9).any(|part| part == b"walsender");
        streaming |= bytes.windows(9).any(|part| part == b"streaming");
        if sender && streaming {
            return Ok(true);
        }
        kept = end.min(8);
        buf.copy_within(end - kept..end, 0);
    }
}

fn recovery_directories(
    admission: &td_alloc::Alloc,
    volume: &Path,
    runtime_root: &Path,
) -> R<(PathBuf, PathBuf)> {
    copy_directories(
        admission,
        volume,
        runtime_root,
        "deploy-",
        "td-mta-recovery-",
    )
}

/// A td-db scratch copy's directories: its work on `volume` and its
/// runtime, named as scratch (`SCRATCH`, `RUN_SCRATCH`), which
/// retirement never counts and the next job removes.
pub(super) fn scratch_directories(
    admission: &td_alloc::Alloc,
    volume: &Path,
    runtime_root: &Path,
) -> R<(PathBuf, PathBuf)> {
    copy_directories(admission, volume, runtime_root, SCRATCH, RUN_SCRATCH)
}

fn copy_directories(
    admission: &td_alloc::Alloc,
    volume: &Path,
    runtime_root: &Path,
    prefix: &str,
    runtime_prefix: &str,
) -> R<(PathBuf, PathBuf)> {
    let work = private_dir_in(admission, volume, prefix)?;
    match private_dir_in(admission, runtime_root, runtime_prefix) {
        Ok(runtime) => Ok((work, runtime)),
        Err(error) => {
            fs::remove_dir(&work)?;
            Err(error)
        }
    }
}

impl Recovery {
    pub(super) fn new(host: &Host, record: &mut Json) -> R<Self> {
        Self::made(host, record, recovery_directories, "recovery")
    }

    /// A copy that serves only a measurement: td-db scratch, recorded as
    /// `key`, which no recovery or retirement reads.
    pub(super) fn scratch(host: &Host, record: &mut Json, key: &str) -> R<Self> {
        Self::made(host, record, scratch_directories, key)
    }

    fn made(
        host: &Host,
        record: &mut Json,
        directories: fn(&td_alloc::Alloc, &Path, &Path) -> R<(PathBuf, PathBuf)>,
        key: &str,
    ) -> R<Self> {
        let admission = host.admission();
        let volume = Path::new(VOLUME);
        recovery_volume(admission)?;
        let point = fmt_in(
            admission,
            format_args!("td_cut_{}", random_hex_in(admission, 16)?),
        )?;
        let mut receipt = Json::Obj(Vec::new());
        set_in(
            admission,
            &mut receipt,
            "point",
            Json::Str(owned_in(admission, &point)?),
        )?;
        set_in(
            admission,
            &mut receipt,
            "status",
            Json::Str(owned_in(admission, "preparing")?),
        )?;
        let (work, runtime) = directories(admission, volume, Path::new("/run"))?;
        let state = Self {
            work,
            runtime,
            point,
            receipt,
            timeline: 0,
            start_lsn: 0,
            receiver: None,
            unit: None,
            holder: None,
        };
        let mut initialize = || -> R<()> {
            fs::set_permissions(&state.runtime, fs::Permissions::from_mode(0o711))?;
            private_subdir(&child_in(admission, &state.work, "wal")?)?;
            let archive = child_in(admission, &state.work, "archive")?;
            private_subdir(&archive)?;
            host.run(host.cmd("chown").arg("root:td-mta").arg(&archive))?;
            fs::set_permissions(archive, fs::Permissions::from_mode(0o750))?;
            // Each trial serves the production socket form from its own directory.
            let socket = child_in(admission, &state.runtime, "socket")?;
            private_subdir(&socket)?;
            host.run(
                host.cmd("chown")
                    .arg(fmt_in(
                        admission,
                        format_args!("td-mta:{}", isolation::DB_GROUP),
                    )?)
                    .arg(&socket),
            )?;
            fs::set_permissions(socket, fs::Permissions::from_mode(0o750))?;
            set_in(
                admission,
                record,
                key,
                Json::Str(owned_in(
                    admission,
                    state.work.to_str().ok_or("recovery path")?,
                )?),
            )
        };
        if let Err(error) = initialize() {
            let _ = fs::remove_dir_all(&state.runtime);
            let _ = fs::remove_dir_all(&state.work);
            return Err(error);
        }
        Ok(state)
    }

    fn source(h: &Deployment) -> R<u32> {
        let reply = h.sql("replication", "IDENTIFY_SYSTEM", &[], false)?;
        let mut fields = reply.split('|');
        require(fields.next() == Some(SYSTEM), "primary system identity")?;
        let timeline = fields.next().ok_or("missing timeline")?.parse::<u32>()?;
        require(
            timeline > 0 && fields.count() == 2,
            "primary replication identity",
        )?;
        Ok(timeline)
    }

    fn streaming(h: &Deployment) -> R<bool> {
        let pid = h.sql(
            "owner",
            "SELECT pid FROM pg_stat_replication WHERE application_name='td_cutover_wal'
             AND usename='td_mta_cutover_backup'",
            &[],
            false,
        )?;
        let Ok(pid) = pid.parse::<u32>() else {
            return Ok(false);
        };
        let mut name = [0; 32];
        let path = td_alloc::format_into(&mut name, format_args!("/proc/{pid}/cmdline"))?;
        match fs::File::open(path) {
            Ok(file) => streaming_cmdline(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn wait(
        &self,
        h: &Host,
        seconds: u64,
        what: &'static str,
        mut predicate: impl FnMut() -> R<bool>,
    ) -> R<()> {
        let end = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < end {
            h.remaining()?;
            if let Some(receiver) = &self.receiver {
                receiver.healthy()?;
            }
            if predicate()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Err(what.into())
    }

    pub(super) fn prepare(&mut self, h: &Deployment) -> R<()> {
        let admission = h.host.admission();
        self.timeline = Self::source(h)?;
        h.check_source()?;
        require(
            h.sql("owner", SETTINGS, &[], false)? == "t|on|t|t|t|t|t",
            "physical backup prerequisites",
        )?;
        self.receiver = Some(Receiver::start(h.host, &self.work)?);
        self.wait(h.host, 20, "streaming replication sender timed out", || {
            Self::streaming(h)
        })?;
        self.base_backup(h)?;
        let archive = child_in(admission, &self.work, "bootstrap.tar")?;
        self.archive_bootstrap(h, &archive)?;
        set_in(
            admission,
            &mut self.receipt,
            "bootstrap_sha256",
            Json::Str(digest_in(admission, &archive)?),
        )?;

        self.start_copy(h, false)?;
        let ns = self.hold(h, "migration", &[])?;
        self.wait(h.host, 40, "migration rehearsal startup timed out", || {
            h.ready_db(&ns)
        })?;
        require(
            h.sql("owner", "SELECT pg_is_in_recovery()", &ns, false)? == "f",
            "writable rehearsal",
        )?;
        h.upgrade(&ns, self)?;
        self.stop_copy(h.host)?;
        self.start_copy(h, true)?;
        self.wait(h.host, 45, "archive recovery startup timed out", || {
            let output = h.host.exec(
                h.host
                    .cmd(h.host.tool("pg_isready")?)
                    .args(["-q", "-h"])
                    .arg(child_in(admission, &self.runtime, "socket")?)
                    .args(["-p", "35432", "-U", "setup_admin", "-d", "td_mta"]),
                &[],
                Duration::from_secs(4),
                false,
            )?;
            Ok(output.status.success())
        })?;
        let identity = self.local(
            h.host,
            "SELECT pg_is_in_recovery(),system_identifier,timeline_id
             FROM pg_control_system(),pg_control_checkpoint()",
        )?;
        require(
            identity == fmt_in(admission, format_args!("t|{SYSTEM}|{}", self.timeline))?,
            "archive recovery identity",
        )?;
        let (lsn, segment) = self.marker(
            h,
            &fmt_in(
                admission,
                format_args!("td_probe_{}", random_hex_in(admission, 16)?),
            )?,
        )?;
        self.feed(h.host, &segment)?;
        let query = fmt_in(
            admission,
            format_args!(
                "SELECT pg_is_in_recovery() AND pg_last_wal_replay_lsn()>='{lsn}'::pg_lsn"
            ),
        )?;
        self.wait(h.host, 60, "intermediate recovery replay timed out", || {
            Ok(self.local(h.host, &query)? == "t")
        })?;
        set_in(admission, &mut self.receipt, "intermediate_lsn", lsn.into())?;
        durable(
            h.host.admission(),
            &crate::common::child_in(h.host.admission(), &self.work, "receipt.json")?,
            &self.receipt,
        )
    }

    /// A fresh, verified online base backup of the primary in `base`.
    pub(super) fn base_backup(&mut self, h: &Deployment) -> R<()> {
        let admission = h.host.admission();
        if self.timeline == 0 {
            self.timeline = Self::source(h)?;
        }
        let base = child_in(admission, &self.work, "base")?;
        h.host.exec(
            h.host
                .cmd(h.host.tool("pg_basebackup")?)
                .args(["-w", "--no-slot", "--wal-method=stream", "-D"])
                .arg(&base)
                .args(["-d", "service=cutover_repl"])
                .env(
                    "PGSERVICEFILE",
                    child_in(admission, Path::new(CONTROL), "service.conf")?,
                ),
            &[],
            Duration::from_secs(1200),
            true,
        )?;
        h.host.exec(
            h.host.cmd(h.host.tool("pg_verifybackup")?).arg(&base),
            &[],
            Duration::from_secs(300),
            true,
        )?;
        let manifest = child_in(admission, &base, "backup_manifest")?;
        (self.receipt, self.start_lsn) =
            read_manifest(admission, &manifest, SYSTEM, self.timeline, &self.receipt)?;
        Ok(())
    }

    fn archive_bootstrap(&self, h: &Deployment, archive: &Path) -> R<()> {
        let admission = h.host.admission();
        let mut tar = h.host.cmd("tar");
        tar.arg("-cf").arg(archive).args(["-C", "/"]);
        let mut include = |path: &Path| -> R<()> {
            tar.arg(path.strip_prefix("/")?);
            Ok(())
        };
        let mail = Path::new(MAIL);
        for name in [
            "postgresql.conf",
            "owner-connection",
            "owner-password",
            "runtime-connection",
            "runtime-password",
            "bootstrap.conf",
            "config-version",
            "account-id",
        ] {
            include(&child_in(admission, mail, name)?)?;
        }
        for entry in fs::read_dir(mail)? {
            let path = entry?.path();
            if path.extension() == Some(OsStr::new("toml")) {
                include(&path)?;
            }
        }
        // Needed while selected; once retired on td's, gone.
        if h.host.debian_tools() || Path::new(DEBIAN_POSTGRES).try_exists()? {
            include(Path::new(DEBIAN_POSTGRES))?;
        }
        for path in [
            Path::new("/var/lib/td-mta/backup-control"),
            Path::new(PG_DROPIN),
            h.previous.parent().ok_or("release parent")?,
        ] {
            include(path)?;
        }
        // The td-built server and its closure once selected: those two store
        // paths, not the rest of /td/store.
        if !h.host.debian_tools() {
            include(Path::new(crate::activate::BINARIES_DROPIN))?;
            let backup = Path::new(crate::activate::BACKUP_DROPIN);
            if backup.try_exists()? {
                include(backup)?;
            }
            for path in crate::activate::selected_store(h.host)? {
                include(&path)?;
            }
        }
        for file in ["service.conf", "marker.pass", "repl.pass"] {
            include(&child_in(admission, Path::new(CONTROL), file)?)?;
        }
        if h.isolated || h.isolation_change {
            include(Path::new(service_database::VAULT))?;
            for file in ["config.json", "isolated.json"] {
                include(&child_in(admission, Path::new(isolation::NOTIFY), file)?)?;
            }
        }
        if h.isolated {
            for path in isolation::backup_files(h.host.admission())? {
                include(&path)?;
            }
        }
        h.host.exec(&mut tar, &[], Duration::from_secs(180), true)?;
        Ok(())
    }

    // A private, writable copy of the base owned by the server account.
    fn copy_base(&self, h: &Deployment, name: &str, standby: bool) -> R<PathBuf> {
        let admission = h.host.admission();
        let data = child_in(admission, &self.work, name)?;
        h.host.exec(
            h.host
                .cmd("cp")
                .args(["-a", "--reflink=auto"])
                .arg(child_in(admission, &self.work, "base")?)
                .arg(&data),
            &[],
            Duration::from_secs(180),
            true,
        )?;
        check_no_links(&data)?;
        for signal in ["recovery.signal", "standby.signal"] {
            remove_file(&child_in(admission, &data, signal)?)?;
        }
        fs::write(child_in(admission, &data, "postgresql.auto.conf")?, b"")?;
        if standby {
            fs::write(child_in(admission, &data, "standby.signal")?, b"")?;
        }
        h.host
            .run(h.host.cmd("chown").args(["-R", "td-mta:td-mta"]).arg(&data))?;
        for dir in [
            child_in(admission, &self.runtime, "cluster")?,
            child_in(admission, &self.runtime, "wal")?,
        ] {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }
        Ok(data)
    }

    fn bind(&self) -> R<&str> {
        let bind = self.runtime.to_str().ok_or("non-UTF8 trial path")?;
        require(unit_path(bind), "invalid trial directory")?;
        Ok(bind)
    }

    fn start_copy(&mut self, h: &Deployment, standby: bool) -> R<()> {
        let admission = h.host.admission();
        let name = if standby { "replay" } else { "migration" };
        let scoped = h
            .plan
            .as_ref()
            .and_then(|p| p.get("service_grants"))
            .is_some();
        let data = self.copy_base(h, name, standby)?;
        let hba = trial_hba(admission, standby, scoped)?;
        self.config_file(h.host, "hba", hba.as_bytes())?;
        self.config_file(h.host, "ident", b"trial root setup_admin\n")?;
        if !standby && scoped {
            self.config_file(
                h.host,
                "admin-hba",
                service_database::private_hba(
                    admission,
                    &child_in(admission, Path::new(PGDATA), "pg_hba.conf")?,
                )?
                .as_bytes(),
            )?;
            self.config_file(h.host, "admin-ident", b"trial root setup_admin\n")?;
        }
        let mut config = self.trial_settings(h)?;
        let bind = self.bind()?;
        if standby {
            let recovery = fmt_in(
                admission,
                format_args!(
                    "recovery_target_timeline='current'\nrecovery_target_action='pause'\n\
                 recovery_target_name='{}'\nrestore_command='cp -- {bind}/wal/%f %p'\n",
                    self.point,
                ),
            )?;
            td_alloc::push_str_in(admission, &mut config, &recovery)?;
        }
        self.config_file(h.host, "conf", config.as_bytes())?;
        let file = fmt_in(admission, format_args!("config_file={bind}/conf"))?;
        let postgres = h.host.tool("postgres")?;
        self.launch(
            h,
            name,
            &data,
            &postgres,
            &[owned_in(admission, "-c")?, file],
        )
    }

    /// A trial's own settings: where it lives, its socket alone, no
    /// archiving or replication, and the limits the primary's WAL needs.
    fn trial_settings(&self, h: &Deployment) -> R<String> {
        let admission = h.host.admission();
        let bind = self.bind()?;
        let mut config = fmt_in(
            admission,
            format_args!(
            "data_directory='{bind}/cluster'\nhba_file='{bind}/hba'\nident_file='{bind}/ident'\n\
             listen_addresses=''\nport='35432'\nunix_socket_directories='{bind}/socket'\n\
             unix_socket_group='{}'\nunix_socket_permissions='0660'\nssl='off'\n\
             shared_preload_libraries=''\narchive_mode='off'\n\
             archive_command=''\nprimary_conninfo=''\nprimary_slot_name=''\nhot_standby='on'\n\
             log_statement='none'\nlog_min_error_statement='panic'\n",
            isolation::DB_GROUP,
        ),
        )?;
        for limit in [
            "max_connections",
            "max_worker_processes",
            "max_wal_senders",
            "max_locks_per_transaction",
            "max_prepared_transactions",
            "track_commit_timestamp",
        ] {
            let value = h.sql(
                "owner",
                &fmt_in(admission, format_args!("SHOW {limit}"))?,
                &[],
                false,
            )?;
            require(
                matches!(value.as_str(), "on" | "off")
                    || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())),
                "unexpected PostgreSQL setting",
            )?;
            td_alloc::write_fmt_in(admission, &mut config, format_args!("{limit}='{value}'\n"))?;
        }
        Ok(config)
    }

    /// A writable copy of the base under the trial's own settings and
    /// `hba`, with the ident map that lets root in as its superuser.
    pub(super) fn start_scratch(&mut self, h: &Deployment, name: &str, hba: &str) -> R<()> {
        let admission = h.host.admission();
        let data = self.copy_base(h, name, false)?;
        self.config_file(h.host, "hba", hba.as_bytes())?;
        self.config_file(h.host, "ident", b"trial root setup_admin\n")?;
        let config = self.trial_settings(h)?;
        self.config_file(h.host, "conf", config.as_bytes())?;
        let bind = self.bind()?;
        let file = fmt_in(admission, format_args!("config_file={bind}/conf"))?;
        let postgres = h.host.tool("postgres")?;
        self.launch(
            h,
            name,
            &data,
            &postgres,
            &[owned_in(admission, "-c")?, file],
        )
    }

    /// A production configuration, run by `postgres`, on a fresh copy of the
    /// base. The command line overrides only where the trial and its files
    /// live, keeps its socket open whatever the fence include says, and stops
    /// archiving and replication. Listen and TLS settings stay in effect.
    pub(super) fn start_staged(
        &mut self,
        h: &Deployment,
        name: &str,
        postgres: &Path,
        conf: &[u8],
        hba: &[u8],
        ident: &[u8],
    ) -> R<()> {
        let admission = h.host.admission();
        let data = self.copy_base(h, name, false)?;
        self.config_file(h.host, "conf", conf)?;
        self.config_file(h.host, "hba", hba)?;
        self.config_file(h.host, "ident", ident)?;
        let bind = self.bind()?;
        let mut args = Vec::new();
        for setting in [
            fmt_in(admission, format_args!("config_file={bind}/conf"))?,
            fmt_in(admission, format_args!("data_directory={bind}/cluster"))?,
            fmt_in(admission, format_args!("hba_file={bind}/hba"))?,
            fmt_in(admission, format_args!("ident_file={bind}/ident"))?,
            fmt_in(
                admission,
                format_args!("unix_socket_directories={bind}/socket"),
            )?,
            owned_in(admission, "unix_socket_permissions=0660")?,
            owned_in(admission, "archive_mode=off")?,
            owned_in(admission, "primary_conninfo=")?,
        ] {
            td_alloc::push_in(admission, &mut args, owned_in(admission, "-c")?)?;
            td_alloc::push_in(admission, &mut args, setting)?;
        }
        self.launch(h, name, &data, postgres, &args)
    }

    fn launch(
        &mut self,
        h: &Deployment,
        name: &str,
        data: &Path,
        postgres: &Path,
        args: &[String],
    ) -> R<()> {
        let admission = h.host.admission();
        let bind = self.bind()?;
        let mount = child_in(admission, &self.runtime, "cluster")?;
        let job = h
            .work
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or("invalid job name")?;
        let unit = fmt_in(
            admission,
            format_args!("td-mta-trial-{}-{name}", self.point),
        )?;
        let mut command = h.host.cmd("systemd-run");
        command
            .args(["--quiet", "--collect"])
            .arg(fmt_in(admission, format_args!("--unit={unit}"))?)
            .arg("--property=Type=exec");
        for property in [
            fmt_in(admission, format_args!("BindsTo=td-mta-{job}.service"))?,
            fmt_in(admission, format_args!("After=td-mta-{job}.service"))?,
            fmt_in(
                admission,
                format_args!("BindPaths={}:{}", data.display(), mount.display()),
            )?,
            fmt_in(
                admission,
                format_args!(
                    "BindReadOnlyPaths={}/archive:{bind}/wal",
                    self.work.display()
                ),
            )?,
            fmt_in(
                admission,
                format_args!("ReadWritePaths={bind}/socket {}", mount.display()),
            )?,
            fmt_in(
                admission,
                format_args!("SupplementaryGroups={}", isolation::DB_GROUP),
            )?,
        ] {
            command.arg(fmt_in(admission, format_args!("--property={property}"))?);
        }
        command
            .args([
                "--property=User=td-mta",
                "--property=Group=td-mta",
                "--property=PrivateNetwork=yes",
                "--property=PrivateTmp=yes",
                "--property=PrivateIPC=yes",
                "--property=PrivateDevices=yes",
                "--property=NoNewPrivileges=yes",
                "--property=ProtectSystem=strict",
                "--property=ProtectHome=yes",
                "--property=KillSignal=SIGINT",
                "--property=TimeoutStopSec=45",
                "--property=UMask=0077",
                "--property=InaccessiblePaths=/var/lib/td-mta /var/lib/td-mta-operator /data",
            ])
            .arg(postgres)
            .arg("-D")
            .arg(mount)
            .args(args);
        self.unit = Some(unit); // systemd may accept the start before losing the reply.
        h.host.run(&mut command)?;
        let pid = self.trial_pid(h.host)?;
        require(
            fs::metadata(fmt_in(admission, format_args!("/proc/{pid}/ns/net"))?)?.ino()
                != fs::metadata("/proc/self/ns/net")?.ino(),
            "trial network isolation",
        )
    }

    pub(super) fn trial_pid(&self, h: &Host) -> R<u32> {
        let unit = self.unit.as_deref().ok_or("missing trial unit")?;
        let pid = h
            .out(
                h.cmd("systemctl")
                    .args(["show", unit, "-p", "MainPID", "--value"]),
            )?
            .parse::<u32>()?;
        require(pid > 0, "trial has no MainPID")?;
        Ok(pid)
    }

    /// Enter the running trial's socket, and `files` over their production
    /// paths, through a mount namespace holder stopped with the trial.
    pub(super) fn hold(
        &mut self,
        h: &Deployment,
        name: &str,
        files: &[(&Path, &Path)],
    ) -> R<Vec<String>> {
        let admission = h.host.admission();
        let unit = fmt_in(
            admission,
            format_args!("td-mta-holder-{}-{name}", self.point),
        )?;
        self.holder = Some(owned_in(admission, &unit)?);
        hold(
            h,
            &unit,
            &child_in(admission, &self.runtime, "socket")?,
            files,
        )
    }

    pub(super) fn config_file(&self, h: &Host, name: &str, data: &[u8]) -> R<()> {
        let path = child_in(h.admission(), &self.runtime, name)?;
        fs::write(&path, data)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        h.run(h.cmd("chown").arg("root:td-mta").arg(path))
    }

    fn admin(&self, h: &Host, database: &str) -> R<std::process::Command> {
        let mut cmd = h.cmd(h.tool("psql")?);
        cmd.args(["-XwqAt", "-v", "ON_ERROR_STOP=1", "-h"])
            .arg(child_in(h.admission(), &self.runtime, "socket")?)
            .args(["-p", "35432", "-U", "setup_admin", "-d", database]);
        Ok(cmd)
    }

    fn local(&self, h: &Host, query: &str) -> R<String> {
        h.out(self.admin(h, "td_mta")?.args(["-c", query]))
    }

    /// A psql connection failure is expected until the server is ready.
    pub(super) fn scratch_ready(&self, host: &Host, timeout: Duration) -> R<bool> {
        let out = host.exec(
            self.admin(host, "td_mta")?.args(["-c", "SELECT 1"]),
            &[],
            timeout,
            false,
        )?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(2) => Ok(false),
            _ => Err("scratch PostgreSQL startup probe failed".into()),
        }
    }

    /// `script` as the trial's superuser in `database`, through the trial's
    /// own peer rule: only a trial whose HBA has that rule admits it.
    pub(super) fn superuser(
        &self,
        h: &Host,
        database: &str,
        script: &str,
        timeout: Duration,
    ) -> R<String> {
        let out = h.exec(
            &mut self.admin(h, database)?,
            script.as_bytes(),
            timeout,
            true,
        )?;
        owned_in(h.admission(), std::str::from_utf8(&out.stdout)?.trim())
    }

    pub(super) fn create_service_logins(
        &self,
        h: &Deployment,
        values: &service_database::Passwords,
    ) -> R<()> {
        let admission = h.host.admission();
        let mut names = String::new();
        for name in service_database::ROLES {
            if !names.is_empty() {
                td_alloc::push_str_in(admission, &mut names, ",")?;
            }
            td_alloc::write_fmt_in(admission, &mut names, format_args!("'td_mta_{name}'"))?;
        }
        let count = self
            .local(
                h.host,
                &fmt_in(
                    admission,
                    format_args!("SELECT count(*) FROM pg_roles WHERE rolname IN ({names})"),
                )?,
            )?
            .parse::<usize>()?;
        if count != 0 {
            require(
                count == service_database::ROLES.len()
                    && self.local(
                        h.host,
                        "SELECT to_regclass('td_mta_service.material_bindings') IS NOT NULL",
                    )? == "t",
                "unexpected pre-existing service logins",
            )?;
        } else {
            let socket = child_in(admission, &self.runtime, "socket")?;
            let args = [
                "-Xwq",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                socket.to_str().ok_or("invalid socket directory")?,
                "-p",
                "35432",
                "-U",
                "setup_admin",
                "-d",
                "td_mta",
            ];
            service_database::create_logins(h.host, &h.host.tool("psql")?, &args, values)?;
        }
        Ok(())
    }

    fn marker(&self, h: &Deployment, name: &str) -> R<(String, String)> {
        let admission = h.host.admission();
        require(
            Self::source(h)? == self.timeline && Self::streaming(h)?,
            "source or receiver changed",
        )?;
        let script = fmt_in(
            admission,
            format_args!(
                "SELECT pg_create_restore_point('{name}') AS lsn \\gset\n\
             SELECT :'lsn',pg_walfile_name(:'lsn');\nSELECT pg_switch_wal();\n"
            ),
        )?;
        let result = h.sql("marker", &script, &[], true)?;
        let mut lines = result.lines();
        let (lsn, segment) = lines
            .next()
            .and_then(|l| l.split_once('|'))
            .ok_or("restore point result lost")?;
        require(
            lines.next().is_some() && lines.next().is_none(),
            "restore point result lost",
        )?;
        parse_lsn(lsn)?;
        require(
            parse_segment(segment)?.0 == self.timeline,
            "restore point timeline",
        )?;
        Ok((owned_in(admission, lsn)?, owned_in(admission, segment)?))
    }

    fn feed(&self, h: &Host, segment: &str) -> R<()> {
        let admission = h.admission();
        let wal = child_in(admission, &self.work, "wal")?;
        let archive = child_in(admission, &self.work, "archive")?;
        let target = child_in(admission, &wal, segment)?;
        self.wait(h, 60, "completed WAL segment timed out", || {
            Ok(target.is_file())
        })?;
        for item in fs::read_dir(&wal)? {
            let item = item?;
            let filename = item.file_name();
            let Some(name) = filename.to_str() else {
                continue;
            };
            if parse_segment(name).is_err() {
                continue;
            }
            let dest = child_in(admission, &archive, name)?;
            if dest.try_exists()? {
                continue;
            }
            let tmp = child_in(admission, &archive, "segment.pending")?;
            h.run(h.cmd("cp").arg("--reflink=auto").arg(item.path()).arg(&tmp))?;
            h.run(h.cmd("chown").arg("root:td-mta").arg(&tmp))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640))?;
            fs::rename(tmp, dest)?;
        }
        Ok(())
    }

    pub(super) fn seal(&mut self, h: &Deployment) -> R<()> {
        let admission = h.host.admission();
        let (lsn, segment) = self.marker(h, &self.point)?;
        set_in(
            admission,
            &mut self.receipt,
            "lsn",
            Json::Str(owned_in(admission, &lsn)?),
        )?;
        set_in(
            admission,
            &mut self.receipt,
            "segment",
            Json::Str(owned_in(admission, &segment)?),
        )?;
        let receipt = child_in(admission, &self.work, "receipt.json")?;
        durable(h.host.admission(), &receipt, &self.receipt)?;
        self.feed(h.host, &segment)?;
        let condition = fmt_in(
            admission,
            format_args!(
                "SELECT pg_is_in_recovery() AND pg_get_wal_replay_pause_state()='paused'
             AND pg_last_wal_replay_lsn()='{lsn}'::pg_lsn"
            ),
        )?;
        self.wait(h.host, 60, "exact recovery pause timed out", || {
            Ok(self.local(h.host, &condition)? == "t")
        })?;
        let compare = child_in(admission, Path::new(CONTROL), "compare-selected.sql")?;
        let (compare, _) = crate::activate::read_file(admission, &compare, 16 * 1024 * 1024)?;
        let compare = std::str::from_utf8(&compare)?;
        let before = h.sql("owner", compare, &[], true)?;
        require(
            !before.is_empty()
                && self.superuser(h.host, "td_mta", compare, Duration::from_secs(40))? == before,
            "selected mail comparison",
        )?;
        require(
            Self::source(h)? == self.timeline && Self::streaming(h)?,
            "final source identity",
        )?;
        self.stop_receiver()?;
        let size = h
            .sql(
                "owner",
                "SELECT pg_size_bytes(current_setting('wal_segment_size'))",
                &[],
                false,
            )?
            .parse::<u64>()?;
        check_continuity(
            admission,
            &child_in(admission, &self.work, "wal")?,
            self.timeline,
            self.start_lsn,
            &segment,
            size,
        )?;
        require(
            self.local(h.host, &condition)? == "t",
            "trial lost recovery pause",
        )?;
        self.stop_copy(h.host)?;
        for (k, v) in [
            ("status", Json::Str(owned_in(admission, "verified")?)),
            ("selected", before.into()),
            ("exact_lsn", true.into()),
            ("receiver_stopped", true.into()),
            ("trial_stopped", true.into()),
        ] {
            set_in(admission, &mut self.receipt, k, v)?;
        }
        durable(h.host.admission(), &receipt, &self.receipt)?;
        h.host.run(h.host.cmd("sync").arg("-f").arg(&self.work))
    }

    fn stop_receiver(&mut self) -> R<()> {
        match self.receiver.take() {
            Some(receiver) => receiver.stop(),
            None => Ok(()),
        }
    }

    pub(super) fn stop_copy(&mut self, h: &Host) -> R<()> {
        stop_recorded_units([&mut self.holder, &mut self.unit], |unit| {
            stop_unit(h, unit)
        })
    }

    pub(super) fn close(&mut self, h: &Deployment) -> R<()> {
        let result = self.stop_receiver();
        if let Err(error) = self.stop_copy(h.host) {
            return result.and(Err(error));
        }
        let parts = remove_working_parts(&self.work);
        let runtime = remove_directory(&self.runtime);
        result.and(parts).and(runtime)
    }

    /// The whole copy, once it served only a measurement: nothing in it
    /// is evidence of anything later.
    pub(super) fn discard(&self) -> R<()> {
        discard_scratch(
            Path::new(VOLUME),
            &self.work,
            self.holder.is_some() || self.unit.is_some() || self.receiver.is_some(),
        )
    }

    /// The unit running this copy's PostgreSQL, while one does.
    pub(super) fn unit_name(&self) -> Option<&str> {
        self.unit.as_deref()
    }

    pub(super) fn discard_rehearsal_base(&self) -> R<()> {
        require(
            self.holder.is_none() && self.unit.is_none(),
            "trial units still running",
        )?;
        remove_part(&self.work, "base")
    }
}

fn stop_recorded_units(
    units: [&mut Option<String>; 2],
    mut stop: impl FnMut(&str) -> R<()>,
) -> R<()> {
    let mut result = Ok(());
    for slot in units {
        if let Some(unit) = slot {
            match stop(unit) {
                Ok(()) => *slot = None,
                Err(error) => result = result.and(Err(error)),
            }
        }
    }
    result
}

/// Whether `name` is a td-db scratch directory's: `SCRATCH` and 24 hex
/// digits, as `private_dir_in` names them.
pub(super) fn scratch_name(name: &str) -> bool {
    named(name, SCRATCH)
}

/// Only a stopped measurement copy can be removed whole.
fn discard_scratch(volume: &Path, work: &Path, in_use: bool) -> R<()> {
    require(!in_use, "trial units still running")?;
    require(
        work.parent() == Some(volume)
            && work
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(scratch_name),
        "only td-db scratch on the recovery volume is discarded whole",
    )?;
    match fs::symlink_metadata(work) {
        Ok(meta) if meta.is_dir() => remove_directory(work),
        Ok(_) => Err("the scratch copy is not a directory".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn named(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|n| n.len() == 24 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Every td-db runtime directory a killed job left in `run`
/// (`RUN_SCRATCH`), removed under the activation lock as
/// `remove_scratch` removes the rest. The paths removed.
pub(super) fn remove_run_scratch(admission: &td_alloc::Alloc, run: &Path) -> R<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(run)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|n| named(n, RUN_SCRATCH))
        {
            continue;
        }
        let path = entry.path();
        require(
            fs::symlink_metadata(&path)?.is_dir(),
            "a td-db scratch path is not a directory",
        )?;
        remove_directory(&path)?;
        td_alloc::push_in(admission, &mut removed, path)?;
    }
    Ok(removed)
}

/// Every td-db scratch a job left: each scratch directory on `volume`,
/// and the `JOB_SCRATCH` inside each job directory in `jobs` named by
/// `job_name`. Run under the activation lock, so no job is using any;
/// the caller has stopped any lingering units. The paths removed; a
/// volume or job directory not there holds none.
pub(super) fn remove_scratch(
    admission: &td_alloc::Alloc,
    volume: &Path,
    jobs: &Path,
    job_name: impl Fn(&str) -> bool,
) -> R<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for (dir, inside) in [(volume, false), (jobs, true)] {
        let entries = match fs::read_dir(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            // A job's directory is entered only as one, never by a link.
            if inside && !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = entry
                .file_name()
                .to_str()
                .map(|n| (scratch_name(n), job_name(n)))
            else {
                continue;
            };
            let path = match (inside, name) {
                (false, (true, _)) => entry.path(),
                (true, (_, true)) => child_in(admission, &entry.path(), JOB_SCRATCH)?,
                _ => continue,
            };
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err("a td-db scratch path is not a directory".into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
            remove_directory(&path)?;
            td_alloc::push_in(admission, &mut removed, path)?;
        }
    }
    Ok(removed)
}

fn remove_directory(path: &Path) -> R<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

/// What a copy's trials and measurements write beside its base.
pub(super) const WORKING_PARTS: &[&str] = &[
    "migration",
    "replay",
    "binaries",
    "archive",
    crate::tddb::rehearsal::SCRATCH_PGDATA,
    JOB_SCRATCH,
];

fn remove_working_parts(copy: &Path) -> R<()> {
    let mut result = Ok(());
    for name in WORKING_PARTS {
        result = result.and(remove_part(copy, name));
    }
    result
}

fn remove_part(copy: &Path, name: &str) -> R<()> {
    let copy = copy.to_str().ok_or("invalid recovery pathname")?;
    let mut namebuf = [0; 4096];
    let path = td_alloc::format_into(&mut namebuf, format_args!("{copy}/{name}"))?;
    remove_directory(Path::new(path))
}

/// After its controller died, a recovery copy's working parts (`copy`, on
/// the recovery volume) and every runtime directory, which only a live
/// controller under the activation lock uses; the copy itself stays.
pub(super) fn close_dead(copy: Option<&Path>) -> R<()> {
    if let Some(copy) = copy {
        require(
            copy.parent() == Some(Path::new(VOLUME))
                && copy
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("deploy-")),
            "the job's recovery copy is not on the recovery volume",
        )?;
        remove_working_parts(copy)?;
    }
    for entry in fs::read_dir("/run")? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("td-mta-recovery-"))
        {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

pub(super) fn stop_unit(h: &Host, unit: &str) -> R<()> {
    h.cleanup_exec(
        h.cmd("systemctl").arg("stop").arg(unit),
        Duration::from_secs(50),
        false,
    )?;
    let state = h.cleanup_exec(
        h.cmd("systemctl")
            .arg("show")
            .arg(unit)
            .args(["-p", "ActiveState", "--value"]),
        Duration::from_secs(40),
        true,
    )?;
    require(
        matches!(
            std::str::from_utf8(&state.stdout)?.trim(),
            "inactive" | "failed"
        ),
        "a transient unit still running after systemctl stop",
    )
}

// A pathname systemd's space- and colon-separated path properties carry intact.
fn unit_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b))
}

fn same_inode(a: &Path, b: &Path) -> R<bool> {
    let (a, b) = (fs::metadata(a)?, fs::metadata(b)?);
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

/// Start `unit`, a root process with no other sandboxing in a mount namespace
/// where `socket` is the production socket directory and each `(source,
/// target)` file is bound read-only over its production path. Returns the
/// prefix that runs a command there: native commands, root's psql and
/// runuser then reach the trial with the production connection settings.
/// The holder is bound to the job and must be stopped with its trial.
pub(super) fn hold(
    h: &Deployment,
    unit: &str,
    socket: &Path,
    files: &[(&Path, &Path)],
) -> R<Vec<String>> {
    let admission = h.host.admission();
    let job = h
        .work
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("invalid job name")?;
    let text = |path: &Path| -> R<String> {
        let text = path.to_str().ok_or("non-UTF8 holder path")?;
        require(unit_path(text), "invalid holder path")?;
        owned_in(admission, text)
    };
    let mut command = h.host.cmd("systemd-run");
    command
        .args(["--quiet", "--collect"])
        .arg(fmt_in(admission, format_args!("--unit={unit}"))?)
        .arg("--property=Type=exec")
        .arg(fmt_in(
            admission,
            format_args!("--property=BindsTo=td-mta-{job}.service"),
        )?)
        .arg(fmt_in(
            admission,
            format_args!("--property=After=td-mta-{job}.service"),
        )?)
        .arg(fmt_in(
            admission,
            format_args!("--property=BindPaths={}:{SOCKET_DIR}", text(socket)?),
        )?);
    for (source, target) in files {
        command.arg(fmt_in(
            admission,
            format_args!(
                "--property=BindReadOnlyPaths={}:{}",
                text(source)?,
                text(target)?
            ),
        )?);
    }
    command.args(["/usr/bin/sleep", "infinity"]);
    h.host.run(&mut command)?;
    let pid = h.pid(unit)?;
    require(
        fs::metadata(fmt_in(admission, format_args!("/proc/{pid}/ns/mnt"))?)?.ino()
            != fs::metadata("/proc/self/ns/mnt")?.ino(),
        "holder mount namespace",
    )?;
    let root = |target: &Path| {
        fmt_in(
            admission,
            format_args!("/proc/{pid}/root{}", target.display()),
        )
    };
    require(
        same_inode(Path::new(&root(Path::new(SOCKET_DIR))?), socket)?,
        "holder socket directory",
    )?;
    for (source, target) in files {
        require(
            same_inode(Path::new(&root(target)?), source)?,
            "holder file binding",
        )?;
    }
    let mut prefix = td_alloc::with_capacity_in(admission, 5)?;
    for word in [
        owned_in(admission, "nsenter")?,
        owned_in(admission, "--target")?,
        fmt_in(admission, format_args!("{pid}"))?,
        owned_in(admission, "--mount")?,
        owned_in(admission, "--")?,
    ] {
        td_alloc::push_in(admission, &mut prefix, word)?;
    }
    Ok(prefix)
}

fn trial_hba(admission: &td_alloc::Alloc, standby: bool, scoped: bool) -> R<String> {
    if standby {
        return owned_in(admission, "local all setup_admin peer map=trial\n");
    }
    let mut rules = String::new();
    if scoped {
        td_alloc::push_str_in(
            admission,
            &mut rules,
            "local td_mta setup_admin peer map=trial\n",
        )?;
        td_alloc::push_str_in(
            admission,
            &mut rules,
            &service_database::hba_rules(admission)?,
        )?;
    }
    td_alloc::push_str_in(
        admission,
        &mut rules,
        "local td_mta td_mta_owner scram-sha-256\n\
         local td_mta td_mta_runtime scram-sha-256\n",
    )?;
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_stopped_scratch_directories_on_the_volume_are_discarded() -> R<()> {
        let root = td_fs::TempDir::new("tddb-discard")?;
        let volume = root.path().join("volume");
        let name = "tddb-0123456789abcdef01234567";
        let work = volume.join(name);
        fs::create_dir(&volume)?;
        for path in [
            volume.join("deploy-0123456789abcdef01234567"),
            volume.join("tddb-0123"),
            volume.join("tddb"),
            root.path().join(name),
        ] {
            fs::create_dir(&path)?;
            assert!(discard_scratch(&volume, &path, false).is_err());
            assert!(path.is_dir());
        }
        fs::write(&work, b"")?;
        assert!(discard_scratch(&volume, &work, false).is_err());
        fs::remove_file(&work)?;
        symlink(root.path().join(name), &work)?;
        assert!(discard_scratch(&volume, &work, false).is_err());
        fs::remove_file(&work)?;
        fs::create_dir(&work)?;
        assert!(discard_scratch(&volume, &work, true).is_err());
        assert!(work.is_dir());
        discard_scratch(&volume, &work, false)?;
        assert!(!work.try_exists()?);
        discard_scratch(&volume, &work, false)
    }

    #[test]
    fn refusing_the_runtime_directory_cleans_the_unpublished_recovery_copy() -> R<()> {
        let parent = td_fs::TempDir::new("physical-directories")?;
        for attempts in 0..4 {
            let result = recovery_directories(
                &td_alloc::Alloc::new(attempts),
                parent.path(),
                parent.path(),
            );
            let error = result.err().ok_or("unexpected recovery directories")?;
            assert!(crate::common::allocation_error(&*error));
            assert!(fs::read_dir(parent.path())?.next().is_none());
        }
        let (work, runtime) =
            recovery_directories(&td_alloc::Alloc::new(4), parent.path(), parent.path())?;
        assert!(work.is_dir() && runtime.is_dir());
        Ok(())
    }

    #[test]
    fn wal_process_markers_can_cross_read_boundaries() -> R<()> {
        for (first, second) in [(b"walsender", b"streaming"), (b"streaming", b"walsender")] {
            let mut cmdline = vec![0; 509];
            cmdline.extend_from_slice(first);
            assert!(!streaming_cmdline(cmdline.as_slice())?);
            cmdline.resize(1022, 0);
            cmdline.extend_from_slice(second);
            assert!(streaming_cmdline(cmdline.as_slice())?);
        }
        Ok(())
    }

    #[test]
    fn failed_trial_units_remain_recorded_for_cleanup() -> R<()> {
        let mut holder = Some(String::from("holder"));
        let mut unit = Some(String::from("trial"));
        let mut seen = Vec::new();
        let refused = stop_recorded_units([&mut holder, &mut unit], |name| {
            seen.push(name.to_owned());
            require(name != "holder", "simulated interruption")
        });
        assert!(refused.is_err());
        assert_eq!(seen, ["holder", "trial"]);
        assert_eq!(holder.as_deref(), Some("holder"));
        assert!(unit.is_none());
        stop_recorded_units([&mut holder, &mut unit], |name| {
            assert_eq!(name, "holder");
            Ok(())
        })?;
        assert!(holder.is_none());
        Ok(())
    }

    #[test]
    fn working_parts_cleanup_continues_after_an_invalid_directory() -> R<()> {
        let root = td_fs::TempDir::new("working-parts")?;
        let migration = root.path().join("migration");
        fs::write(&migration, b"unexpected file")?;
        for name in ["archive", "binaries", "replay", "base"] {
            fs::create_dir(root.path().join(name))?;
        }
        assert!(remove_working_parts(root.path()).is_err());
        assert!(migration.is_file());
        assert!(root.path().join("base").is_dir());
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn replay_archive_requires_every_segment_across_a_log_boundary() -> R<()> {
        let dir = td_fs::TempDir::new("recovery-wal")?;
        let size = 16 * 1024 * 1024;
        let start = parse_lsn("1/FF010010")?;
        let first = child_in(&UNLIMITED, dir.path(), "0000000700000001000000FF")?;
        let final_segment = "000000070000000200000000";
        let last = child_in(&UNLIMITED, dir.path(), final_segment)?;
        fs::File::create(&first)?.set_len(size)?;
        fs::File::create(&last)?.set_len(size)?;
        check_continuity(&UNLIMITED, dir.path(), 7, start, final_segment, size)?;
        assert!(check_continuity(&UNLIMITED, dir.path(), 8, start, final_segment, size).is_err());
        assert!(check_continuity(
            &UNLIMITED,
            dir.path(),
            7,
            start,
            "000000070000000100000100",
            size
        )
        .is_err());
        assert!(check_continuity(
            &UNLIMITED,
            dir.path(),
            7,
            start,
            "0000000700000001000000FE",
            size
        )
        .is_err());
        fs::File::create(&first)?.set_len(size - 1)?;
        assert!(check_continuity(&UNLIMITED, dir.path(), 7, start, final_segment, size).is_err());
        fs::remove_file(&first)?;
        symlink(&last, &first)?;
        assert!(check_continuity(&UNLIMITED, dir.path(), 7, start, final_segment, size).is_err());
        assert!(check_no_links(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn manifest_pins_one_source_timeline_and_a_valid_lsn() -> R<()> {
        let dir = td_fs::TempDir::new("recovery-manifest")?;
        let manifest = child_in(&UNLIMITED, dir.path(), "backup_manifest")?;
        for (system, timeline, start, valid) in [
            (SYSTEM, 7, "A/FF000010", true),
            ("1", 7, "A/FF000010", false),
            (SYSTEM, 8, "A/FF000010", false),
            (SYSTEM, 7, "A/1;0", false),
            (SYSTEM, 7, "100000000/1", false),
        ] {
            fs::write(
                &manifest,
                format!(
                    r#"{{"System-Identifier":{system},"WAL-Ranges":[{{"Timeline":{timeline},"Start-LSN":"{start}"}}]}}"#
                ),
            )?;
            let result = read_manifest(&UNLIMITED, &manifest, SYSTEM, 7, &Json::Obj(Vec::new()));
            assert_eq!(result.is_ok(), valid);
            if valid {
                assert_eq!(result?.1, 0xA_FF00_0010);
            }
        }
        Ok(())
    }

    #[test]
    fn manifest_receipt_uses_only_the_verified_range_and_the_callers_storage() -> R<()> {
        let root = td_fs::TempDir::new("manifest-evidence")?;
        let path = root.path().join("backup_manifest");
        let range = r#"{"Timeline":7,"Start-LSN":"5/AB","End-LSN":"5/FF","extra":[null,true]}"#;
        let input =
            format!(r#"{{"System-Identifier":{SYSTEM},"WAL-Ranges":[{range}],"Files":[]}}"#);
        fs::write(&path, &input)?;
        let before = td_json::parse(r#"{"status":"preparing"}"#)?;
        let checksum = digest_in(&UNLIMITED, &path)?;
        let mut success = false;
        for attempts in 0..128 {
            let result = read_manifest(&td_alloc::Alloc::new(attempts), &path, SYSTEM, 7, &before);
            assert_eq!(before.to_canonical(), r#"{"status":"preparing"}"#);
            match result {
                Err(e) => assert!(crate::common::allocation_error(&*e), "{e}"),
                Ok((receipt, start)) => {
                    assert!(attempts > 1);
                    assert_eq!(start, 0x5_0000_00AB);
                    assert_eq!(receipt.get("wal_range"), Some(&td_json::parse(range)?));
                    assert_eq!(
                        receipt.get("manifest_sha256").and_then(Json::as_str),
                        Some(checksum.as_str())
                    );
                    assert_eq!(receipt.get("status"), before.get("status"));
                    assert!(receipt.get("Files").is_none());
                    success = true;
                    break;
                }
            }
        }
        assert!(success);
        for broken in [
            input.replace(r#""Files":[]"#, r#""Files":[{"Path":"a","Path":"b"}]"#),
            format!("{input} garbage"),
            input.replace(r#""Files":[]"#, r#" "Files":[{"Path":}]"#),
        ] {
            fs::write(&path, broken)?;
            assert!(read_manifest(&UNLIMITED, &path, SYSTEM, 7, &before).is_err());
        }
        fs::File::create(&path)?.set_len(u64::from(u32::MAX))?;
        let error = read_manifest(&td_alloc::Alloc::new(0), &path, SYSTEM, 7, &before)
            .err()
            .ok_or("oversized manifest accepted")?;
        assert_eq!(
            error.to_string(),
            "backup manifest exceeds JSON arena offsets"
        );
        Ok(())
    }

    #[test]
    fn verified_manifest_accepts_large_files_arrays_without_retaining_their_entries() -> R<()> {
        use std::io::Write;
        let root = td_fs::TempDir::new("manifest-files")?;
        let path = root.path().join("backup_manifest");
        let mut file = std::io::BufWriter::new(fs::File::create(&path)?);
        write!(
            file,
            r#"{{"PostgreSQL-Backup-Manifest-Version":2,"System-Identifier":{SYSTEM},"Files":["#
        )?;
        for i in 0..4096 {
            if i != 0 {
                file.write_all(b",")?;
            }
            write!(
                file,
                r#"{{"Path":"base/1/{i}","Size":8192,"Last-Modified":"2026-12-01 00:00:00 GMT","Checksum-Algorithm":"CRC32C","Checksum":"CAFEFEED"}}"#
            )?;
        }
        file.write_all(br#"],"WAL-Ranges":[{"Timeline":7,"Start-LSN":"0/40","End-LSN":"0/50"}]}"#)?;
        file.flush()?;
        let (receipt, start) = read_manifest(&UNLIMITED, &path, SYSTEM, 7, &Json::Obj(Vec::new()))?;
        assert_eq!(start, 64);
        assert!(receipt.get("Files").is_none());
        assert_eq!(
            receipt
                .get("wal_range")
                .and_then(|v| v.get("End-LSN"))
                .and_then(Json::as_str),
            Some("0/50")
        );
        Ok(())
    }

    #[test]
    fn trial_logins_use_scram_on_the_socket_and_admin_peer_only_privately() -> R<()> {
        assert_eq!(
            trial_hba(&UNLIMITED, true, true)?,
            "local all setup_admin peer map=trial\n"
        );
        for (scoped, count) in [(false, 2), (true, 2 + service_database::ROLES.len())] {
            let rules = trial_hba(&UNLIMITED, false, scoped)?;
            assert_eq!(
                rules
                    .lines()
                    .filter(|line| line.starts_with("local td_mta td_mta_")
                        && line.ends_with(" scram-sha-256"))
                    .count(),
                count
            );
            for line in rules.lines() {
                assert!(
                    line == "local td_mta setup_admin peer map=trial"
                        || line.ends_with(" scram-sha-256")
                );
                assert!(line.starts_with("local "));
            }
            assert_eq!(rules.contains("setup_admin"), scoped);
        }
        Ok(())
    }

    #[test]
    fn holder_paths_are_absolute_and_free_of_unit_separators() {
        for valid in ["/run/td-mta-recovery-ab12/socket", SOCKET_DIR, PG_DROPIN] {
            assert!(unit_path(valid), "{valid}");
        }
        for invalid in ["relative", "/a b", "/a:b", "/a\\b", "/a\nb", ""] {
            assert!(!unit_path(invalid), "{invalid}");
        }
    }
}

#[cfg(test)]
#[path = "tests/physical_pg.rs"]
mod postgres_test;
