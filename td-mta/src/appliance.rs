//! What the server's image runs (SERVER.md, "The image"): the units, and the
//! commands of an SSH key as the login shell of `td-mta`.
use super::operator::{self, Options};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    net::{Ipv4Addr, TcpListener},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{chown, DirBuilderExt, MetadataExt, PermissionsExt},
            net::UnixListener,
            process::CommandExt,
        },
    },
    path::Path,
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};
use td_mta::{
    network_time, ports,
    schema_step::{self, Database, State},
    tddb::{MailSchema, Store},
};

const OWN: &str = "/bin/td-mta";
const DATABASE: &str = "/bin/td-db-server";
const LOGIN: &str = "/bin/td-login";
const RUN: &str = "/run/td-mta";
const STORE: &str = "/var/home/td-mta/mail.store";
const SETTINGS: &str = "/etc/td-mta/database";
/// The size of an empty store. It grows by itself.
const SIZE: &str = "256M";
/// What the readiness probe may use of the memory.
const READY: usize = 64 << 20;

/// Run `td-mta appliance WHAT`.
pub(super) fn unit(mut args: impl Iterator<Item = OsString>) -> io::Result<ExitCode> {
    let what = args.next();
    let what = what.as_deref().and_then(OsStr::to_str).unwrap_or_default();
    match (what, args.next()) {
        ("database", None) => {
            until_usable(Path::new(network_time::STATUS), || {
                thread::sleep(Duration::from_secs(1));
            });
            database(Path::new(STORE))
        }
        ("database-ready", None) => Ok(match ready() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                super::configuration_failure(
                    &mut io::stdout(),
                    "database-ready",
                    super::adapter("store", error),
                )?;
                ExitCode::FAILURE
            }
        }),
        ("receive", None) => listen(25, "td-mta-in", what),
        ("web", None) => listen(443, "td-mta-web", what),
        ("acme", None) => listen(80, "td-mta-acme", what),
        ("copy", None) => copying(),
        _ => Ok(ExitCode::from(2)),
    }
}

/// Wait until the machine's clock may go into the store. The store's server
/// writes it from when the store is made, and later on its own too.
fn until_usable(status: &Path, mut pause: impl FnMut()) {
    let mut waits = false;
    while !network_time::usable(status) {
        if !waits {
            waits = true;
            // The wait must not end because the line is lost.
            let line = "{\"schema\":1,\"service\":\"database\",\"state\":\"waiting-for-time\"}";
            let _ = writeln!(io::stdout(), "{line}");
        }
        pause();
    }
}

/// Make the store on the first start, and serve it.
fn database(store: &Path) -> io::Result<ExitCode> {
    if !store.try_exists()? {
        // One that was cut short is no store.
        let new = store.with_extension("new");
        match fs::remove_file(&new) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
        // The store server reads the schema from a path: here its input.
        let mut create = Command::new(DATABASE);
        create.args(["create", "--size", SIZE, "--schema", "/proc/self/fd/0"]);
        create.arg("--store").arg(&new).stdin(Stdio::piped());
        let mut create = create.spawn()?;
        let sent = match create.stdin.take() {
            Some(mut input) => input.write_all(td_mta_schema::SCHEMA.as_bytes()),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        if !create.wait()?.success() {
            return Ok(ExitCode::FAILURE);
        }
        sent?;
        fs::rename(&new, store)?;
        if let Some(parent) = store.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
    }
    let mut serve = Command::new(DATABASE);
    serve.args(["serve", "--run", RUN, "--config", SETTINGS]);
    Err(serve.arg("--store").arg(store).exec())
}

/// Whether the store takes a connection from this program, which it does
/// only under the schema that the program knows. Each probe takes a store of
/// the version before along on its way there. That begins only once the
/// system will not go back by itself to the one before, which cannot use the
/// store afterwards.
fn ready() -> Result<(), ports::Error> {
    let budget = td_alloc::Budget::new(READY).map_err(|_| ports::Error::Capacity)?;
    let schema = MailSchema::load(&budget)?;
    let run = Path::new(RUN);
    let database = Database {
        program: Path::new(DATABASE),
        run,
    };
    let may = schema_step::system_is_well(Path::new(schema_step::HEALTH));
    let place = schema_step::advance(database, schema.schema().version(), may);
    if place.map_err(|_| ports::Error::Busy)?.state != State::Same {
        return Err(ports::Error::Schema);
    }
    let store = Store {
        schema: &schema,
        run,
        budget: &budget,
    };
    store.answers(Instant::now() + Duration::from_secs(10))
}

/// Take the one port as root, and give it to a process of `user` as its
/// standard input.
fn listen(port: u16, user: &str, role: &str) -> io::Result<ExitCode> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
    let mut serve = Command::new(LOGIN);
    serve.args(["exec-service-as", user, "--", OWN, "serve", role]);
    if role == "web" {
        // Not by /home, a symlink, which the service refuses.
        serve.args(["--scratch", "/var/home/td-mta-web"]);
    }
    Err(serve.stdin(OwnedFd::from(listener)).exec())
}

/// Make the desk of the service that copies accounts, where only root and
/// the operator come in, and give it to that service as its standard input.
/// The service itself could make none there.
fn desk(path: &Path, group: u32) -> io::Result<UnixListener> {
    let place = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    match fs::DirBuilder::new().mode(0o700).create(place) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        other => other?,
    }
    // Nobody comes in until it is ready.
    fs::set_permissions(place, fs::Permissions::from_mode(0o700))?;
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    let desk = UnixListener::bind(path)?;
    for (path, mode) in [(path, 0o660), (place, 0o710)] {
        chown(path, None, Some(group))?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(desk)
}

fn copying() -> io::Result<ExitCode> {
    // The directory of the store's sockets is the operator's.
    let desk = desk(Path::new(operator::DESK), fs::metadata(RUN)?.gid())?;
    let mut serve = Command::new(LOGIN);
    serve.args(["exec-service-as", "td-mta-copy", "--", OWN, "serve", "copy"]);
    Err(serve.stdin(OwnedFd::from(desk)).exec())
}

/// Run the request that came over SSH, as the key's role allows. The key's
/// forced command names the role. Without one there is no request in the
/// environment, so what a client sends never chooses its role.
pub(super) fn session(mut args: impl Iterator<Item = OsString>) -> io::Result<ExitCode> {
    let role = args.next();
    let role = role.as_deref().and_then(OsStr::to_str).unwrap_or_default();
    let request = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    match Options::requested(role, &request) {
        Some(options) if args.next().is_none() => operator::run(&options),
        _ => Ok(ExitCode::from(2)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_store_is_not_touched_while_the_clock_is_refused() {
        let place = td_fs::TempDir::new("td-mta-appliance").unwrap();
        let status = place.path().join("status");
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let refused = format!("last-sync never\nlast-result offline\nrefused {boot}");
        fs::write(&status, refused).unwrap();
        let uptime = fs::read_to_string("/proc/uptime").unwrap();
        let uptime: u64 = uptime.split('.').next().unwrap().parse().unwrap();
        let now = network_time::machine() / 1000;
        let heard = format!(
            "last-sync {} {} {}\nlast-result corrected\n",
            td_civil::format_rfc3339_utc(now),
            boot.trim_end(),
            uptime * 1000
        );
        let mut waits = 0;
        until_usable(&status, || {
            waits += 1;
            if waits == 3 {
                fs::write(&status, &heard).unwrap();
            }
        });
        assert_eq!(waits, 3);
    }

    #[test]
    fn a_desk_is_made_anew_for_its_group_alone() {
        let place = td_fs::TempDir::new("td-mta-desk").unwrap();
        let path = place.path().join("own").join("desk");
        let group = fs::metadata(place.path()).unwrap().gid();
        for _ in 0..2 {
            let desk = desk(&path, group).unwrap();
            for (path, mode) in [(&*path, 0o660), (path.parent().unwrap(), 0o710)] {
                let found = fs::metadata(path).unwrap();
                assert_eq!((found.mode() & 0o7777, found.gid()), (mode, group));
            }
            let _visitor = std::os::unix::net::UnixStream::connect(&path).unwrap();
            desk.accept().unwrap();
        }
    }
}
