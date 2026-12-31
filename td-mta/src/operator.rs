//! What the operator of the mail server can ask for (SERVER.md, "Operator
//! commands").
use super::{adapter, json_text, Failure};
use std::{
    borrow::Cow,
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};
use td_mta::{
    account_configuration::{self as edits, Edit, Full, SmartHost},
    config::{
        identities::MAX_ACCOUNTS,
        policy::{Mode, MAX_AGE},
        routing::{MAX_ALIASES, MAX_DOMAINS},
    },
    ids::{AccountId, DeviceId, IdentityId},
    machine::{Listening, Machine},
    mta_sts, network_time, ports,
    schema_step::{self, Database, Place, State},
    tddb::{self, MailSchema, Owner, Store, MAX_POLICIES},
};

mod backup;
mod copying;
mod status;

/// Where the service that copies accounts takes them in.
pub(super) const DESK: &str = "/run/td-mta-copy/desk";

/// What a command may use of the memory.
const BUDGET: usize = 64 << 20;
/// How long a command may take in the store.
const TIME: Duration = Duration::from_secs(60);
/// The longest input of a password and certificates.
const MAX_SECRET: u64 = 2 << 20;
/// How many events `logs` shows if nobody says.
const LOGS: usize = 100;
/// The commands that write nothing into the store.
const LOOKS: &[&str] = &[
    "account-copy-report",
    "account-list",
    "backup",
    "device-list",
    "dns",
    "logs",
    "status",
];

pub(super) struct Options {
    run: PathBuf,
    mail: PathBuf,
    resolvers: PathBuf,
    time: PathBuf,
    health: PathBuf,
    store: PathBuf,
    database: PathBuf,
    database_config: PathBuf,
    desk: PathBuf,
    smtp: SocketAddr,
    https: SocketAddr,
    words: Vec<String>,
}

impl Options {
    /// The files of the server's image.
    fn image() -> Self {
        Self {
            run: "/run/td-mta".into(),
            mail: "/var/lib/td/mail".into(),
            resolvers: "/etc/resolv.conf".into(),
            time: network_time::STATUS.into(),
            health: schema_step::HEALTH.into(),
            store: "/var/home/td-mta/mail.store".into(),
            database: "/bin/td-db-server".into(),
            database_config: "/etc/td-mta/database".into(),
            desk: DESK.into(),
            smtp: (Ipv4Addr::LOCALHOST, 25).into(),
            https: (Ipv4Addr::LOCALHOST, 443).into(),
            words: Vec::new(),
        }
    }

    /// The directory of the store, which whoever changes the store locks.
    fn place(&self) -> io::Result<File> {
        let place = self.store.parent().unwrap_or(Path::new("/"));
        let here = place.as_os_str().is_empty();
        File::open(if here { Path::new(".") } else { place })
    }

    /// The command in `request`, if a key with this role may run it. Its
    /// words are never options.
    pub(super) fn requested(role: &str, request: &str) -> Option<Self> {
        let allowed = match role {
            "operator" => true,
            "backup" => matches!(request, "backup" | "status"),
            _ => false,
        };
        let words: Vec<String> = request
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        allowed.then(|| Self {
            words,
            ..Self::image()
        })
    }
}

/// The machine's files come from options, which only a test and the image
/// give. The command is what is left.
pub(super) fn arguments(args: impl Iterator<Item = OsString>) -> Option<Options> {
    let mut options = Options::image();
    let mut args = args.map(OsString::into_string);
    while let Some(word) = args.next() {
        let word = word.ok()?;
        let place = match word.as_str() {
            _ if !options.words.is_empty() => {
                options.words.push(word);
                continue;
            }
            "--smtp" | "--https" => {
                let place = match word.as_str() {
                    "--smtp" => &mut options.smtp,
                    _ => &mut options.https,
                };
                *place = args.next()?.ok()?.parse().ok()?;
                continue;
            }
            "--run" => &mut options.run,
            "--mail" => &mut options.mail,
            "--resolvers" => &mut options.resolvers,
            "--time" => &mut options.time,
            "--health" => &mut options.health,
            "--store" => &mut options.store,
            "--database" => &mut options.database,
            "--database-config" => &mut options.database_config,
            "--desk" => &mut options.desk,
            _ => {
                options.words.push(word);
                continue;
            }
        };
        *place = args.next()?.ok()?.into();
    }
    Some(options)
}

/// What a command answers: the fields of its line, and whether all is well.
struct Answer {
    fields: String,
    well: bool,
}
impl From<String> for Answer {
    fn from(fields: String) -> Self {
        Self { fields, well: true }
    }
}

/// Run one command and print its line.
pub(super) fn run(options: &Options) -> io::Result<ExitCode> {
    let command = options.words.first().map_or("", String::as_str);
    // Until the clock can be used the store is not there.
    let result = execute(options).map_err(|why| {
        if why.stage == "store" && !network_time::usable(&options.time) {
            Refusal::clock()
        } else {
            why
        }
    });
    let mut out = io::stdout().lock();
    let name = json_text(command);
    let code = match result {
        // The whole output was the backup, or a report.
        Ok(None) => return Ok(ExitCode::SUCCESS),
        Ok(Some(answer)) => {
            writeln!(
                out,
                "{{\"schema\":1,\"command\":\"{name}\",\"status\":\"ok\"{}}}",
                answer.fields
            )?;
            if answer.well {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(refusal) => {
            let mut err = io::stderr().lock();
            let out: &mut dyn Write = if matches!(command, "backup" | "account-copy-report") {
                &mut err
            } else {
                &mut out
            };
            writeln!(
                out,
                "{{\"schema\":1,\"command\":\"{name}\",\"status\":\"error\",\
                 \"stage\":\"{}\",\"error\":\"{}\",\"help\":\"{}\"}}",
                refusal.stage,
                refusal.code,
                json_text(&refusal.help)
            )?;
            if refusal.stage == "arguments" {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    };
    out.flush()?;
    Ok(code)
}

/// Why nothing was done, and what to do about it.
struct Refusal {
    stage: &'static str,
    code: &'static str,
    help: String,
}
impl Refusal {
    fn clock() -> Self {
        let help = "the machine does not know the time yet, which takes ten minutes at most \
                    after a start: try again. If status then still names machine-clock, put \
                    the clock of the machine's host right and restart the machine";
        Self::new("machine", "clock", help)
    }
    fn new(stage: &'static str, code: &'static str, help: impl Into<String>) -> Self {
        Self {
            stage,
            code,
            help: help.into(),
        }
    }
}
impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        Self::new(failure.stage, failure.code, "")
    }
}
impl From<ports::Error> for Refusal {
    fn from(error: ports::Error) -> Self {
        let mut why = Self::from(adapter("store", error));
        let help = match error {
            ports::Error::Schema => {
                "the store has another version than this system: status says more"
            }
            ports::Error::Busy | ports::Error::Deadline => {
                "the store did not do it in time: repeat the command, and look at status if \
                 that ends the same"
            }
            _ => "",
        };
        why.help = help.into();
        why
    }
}
impl Refusal {
    /// Why a backup, whose store is at `place`, does not come to this
    /// system's version. The server and its own store are as they were.
    fn unfit(place: Place) -> Self {
        let Place { store, program, .. } = place;
        let short = match place.state {
            State::Refused => place.short,
            _ => 0,
        };
        let code = Self::from(place).code;
        let help = match code {
            "no-room" => {
                "its new indexes may need more than the data disk has left. Give the disk more \
                 and restore again. Bytes that are lacking"
            }
            "newer" => "restore it on a system as new as the one it comes from",
            "refused" => {
                "the store's server did not begin the change. The backup is whole: restore \
                 it on a system of its own version, and do not update that one before a newer \
                 system is there"
            }
            "failed" => {
                "what is stored does not fit this system. The backup is whole: restore it on a \
                 system of its own version, and do not update that one before a newer system is \
                 there"
            }
            "stuck" => {
                "the change had not moved for half an hour. The backup is whole: restore \
                 it again, and if that ends the same, on a system of its own version"
            }
            _ => {
                "restore it on a system of its own version, and update that one from version to \
                 version"
            }
        };
        let what = format_args!(
            "the backup has version {store}, this system needs {program}, and nothing was \
             restored"
        );
        let storage = td_alloc::Alloc::UNLIMITED;
        let text = if short > 0 {
            td_alloc::format_in(&storage, format_args!("{what}: {help}: {short}"))
        } else {
            td_alloc::format_in(&storage, format_args!("{what}: {help}"))
        };
        Self::new("store", code, text.unwrap_or_else(|_| help.into()))
    }
}

/// Why the store does not come to this system's version by itself.
impl From<Place> for Refusal {
    fn from(place: Place) -> Self {
        let Place { store, program, .. } = place;
        let short = match place.state {
            State::Refused => place.short,
            _ => 0,
        };
        let (code, help) = match place.state {
            State::Refused if short > 0 => (
                "no-room",
                "its new indexes may need more than the store and its disk have. Give the data \
                 disk more, after which it goes on by itself, or go back with rollback, which \
                 loses nothing. Bytes that are lacking",
            ),
            State::Unknown if store > program => (
                "newer",
                "a newer system changed it, and this one cannot use it any more: install the \
                 newer one again with update-from-source. Mail is as it was. To stay with this \
                 system, restore a backup from before that update on a new server",
            ),
            State::Unknown => (
                "older",
                "this one can only change a store of the version before: install a system from \
                 in between first",
            ),
            State::Refused => (
                "refused",
                "the store's server does not begin the change. Go back with rollback, which \
                 loses nothing",
            ),
            State::Failed => (
                "failed",
                "what is stored does not fit the new version, and the store takes no change \
                 now: go back with rollback, which loses nothing",
            ),
            _ => (
                "stuck",
                "the change to the new version has not moved for half an hour: \
                 /var/log/svc/mta-db.log may say why. Go back with rollback, which loses \
                 nothing",
            ),
        };
        let versions = format_args!("the store has version {store}, this system needs {program}");
        let storage = td_alloc::Alloc::UNLIMITED;
        let text = if short > 0 {
            td_alloc::format_in(&storage, format_args!("{versions}: {help}: {short}"))
        } else {
            td_alloc::format_in(&storage, format_args!("{versions}: {help}"))
        };
        Self::new("store", code, text.unwrap_or_else(|_| help.into()))
    }
}
impl From<tddb::Failure> for Refusal {
    fn from(error: tddb::Failure) -> Self {
        match error {
            tddb::Failure::Text(why) => Self::new("configuration", "refused", why),
            tddb::Failure::Secret => Self::new(
                "input",
                "secret",
                "it is empty, too long, or not of the kind asked for",
            ),
            tddb::Failure::Superseded => Self::new(
                "store",
                "superseded",
                "another command was faster and nothing was changed: repeat this one",
            ),
            tddb::Failure::Unknown => Self::new(
                "store",
                "unknown",
                "the change may have been made: look before you repeat it",
            ),
            tddb::Failure::Clock => Self::clock(),
            tddb::Failure::Store(error) => error.into(),
        }
    }
}
impl From<edits::Error> for Refusal {
    fn from(error: edits::Error) -> Self {
        let (code, help) = match error {
            edits::Error::Syntax => ("syntax", "what is stored cannot be read"),
            edits::Error::Capacity => ("capacity", "it is as long as it may be"),
            edits::Error::Missing => ("missing", "it lacks what this needs"),
            edits::Error::Conflict => ("conflict", "it has this already"),
            edits::Error::Invalid => (
                "invalid",
                "what was given cannot be used: an address is NAME@DOMAIN, in the letters, \
                 digits and signs of ASCII",
            ),
        };
        Self::new("configuration", code, help)
    }
}
impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::new("files", "io", error.to_string())
    }
}

const USAGE: &str = "accept-terms | smart-host-set HOST PORT USER < PASSWORD [AND CERTIFICATES] | \
account-create ADDRESS [NAME] | account-list | \
address-add ACCOUNT-ADDRESS NEW-ADDRESS | address-remove ADDRESS | \
account-copy ADDRESS URL USER [--new-address] [--trash NUMBER] < PASSWORD | \
account-copy ADDRESS URL USER --only-new [--new-address] [--without NUMBER] < PASSWORD | \
account-copy ADDRESS URL USER --back-to-copying [--new-address] [--trash NUMBER] < PASSWORD | \
account-copy-stop ADDRESS | \
account-copy-report ADDRESS | device-create ADDRESS LABEL | device-list ADDRESS | device-revoke ADDRESS ID | \
mta-sts-set DOMAIN testing|enforce|none|off [SECONDS] | route-repair | dns | status | logs [COUNT] | \
backup-key-set < PUBLIC-KEY | backup | restore < BACKUP";

/// All of the standard input, up to `most` bytes.
fn input(most: u64) -> Result<Vec<u8>, Refusal> {
    let mut input = Vec::new();
    io::stdin().lock().take(most + 1).read_to_end(&mut input)?;
    if input.len() as u64 > most {
        let help = format!("the input is longer than {most} bytes");
        return Err(Refusal::new("input", "length", help));
    }
    Ok(input)
}

fn execute(options: &Options) -> Result<Option<Answer>, Refusal> {
    if options.words.iter().any(String::is_empty) {
        return Err(Refusal::new("arguments", "invalid-arguments", USAGE));
    }
    let mut words = [""; 4];
    let mut rest = String::new();
    for (index, word) in options.words.iter().enumerate() {
        match words.get_mut(index) {
            Some(cell) => *cell = word,
            None => {
                rest.push(' ');
                rest.push_str(word);
            }
        }
    }
    let [command, ..] = words;
    if !USAGE
        .split(" | ")
        .any(|one| one.split(' ').next() == Some(command))
    {
        return Err(Refusal::new("arguments", "invalid-arguments", USAGE));
    }
    if !LOOKS.contains(&command) && !network_time::usable(&options.time) {
        return Err(Refusal::clock());
    }
    let budget = td_alloc::Budget::new(BUDGET).map_err(|_| ports::Error::Capacity)?;
    let schema = MailSchema::load(&budget)?;
    let context = Context {
        options,
        machine: machine(
            options,
            &budget,
            matches!(command, "dns" | "smart-host-set"),
        )?,
        store: Store {
            schema: &schema,
            run: &options.run,
            budget: &budget,
        },
    };
    let answer = match (words, rest.as_str()) {
        (["accept-terms", "", ..], _) => context.accept_terms()?,
        (["smart-host-set", host, port, user], "") if !user.is_empty() => {
            context.smart_host(host, port, user)?
        }
        (["account-create", address, first, second], rest) if !address.is_empty() => {
            let name = format!("{first} {second}{rest}");
            context.create_account(address, name.trim_end())?
        }
        (["account-list", "", ..], _) => context.accounts()?,
        (["address-add", address, new, ""], _) if !new.is_empty() => {
            context.add_address(address, new)?
        }
        (["address-remove", address, "", _], _) if !address.is_empty() => {
            context.remove_address(address)?
        }
        (["account-copy", address, session, login], rest) if !login.is_empty() => {
            let way = copying::Way::read(rest);
            let way = way.ok_or_else(|| Refusal::new("arguments", "invalid-arguments", USAGE))?;
            context.copy(address, session, login, way)?
        }
        (["account-copy-stop", address, "", _], _) if !address.is_empty() => {
            context.stop_copy(address)?
        }
        (["account-copy-report", address, "", _], _) if !address.is_empty() => {
            context.copy_report(address, &mut io::stdout().lock())?;
            return Ok(None);
        }
        (["device-create", address, first, second], rest) if !first.is_empty() => {
            let label = format!("{first} {second}{rest}");
            context.create_device(address, label.trim_end())?
        }
        (["device-list", address, "", _], _) if !address.is_empty() => context.devices(address)?,
        (["device-revoke", address, id, ""], _) if !id.is_empty() => {
            context.revoke_device(address, id)?
        }
        (["mta-sts-set", domain, mode, age], "") if !mode.is_empty() => {
            context.set_policy(domain, mode, age)?
        }
        (["route-repair", "", ..], _) => context.repair()?,
        (["dns", "", ..], _) => context.dns()?,
        (["status", "", ..], _) => context.status()?,
        (["logs", count, "", _], _) => context.logs(count)?,
        (["backup", "", ..], _) => {
            context.backup(&mut io::stdout().lock())?;
            return Ok(None);
        }
        (["backup-key-set", "", ..], _) => context.backup_key()?,
        (["restore", "", ..], _) => context.restore()?,
        _ => return Err(Refusal::new("arguments", "invalid-arguments", USAGE)),
    };
    Ok(Some(answer))
}

/// This machine, which only a command that `asks` DNS needs its servers for.
/// The others also work while the network names none.
fn machine(options: &Options, budget: &td_alloc::Budget, asks: bool) -> Result<Machine, Refusal> {
    let text = |path, stage| super::serve::text(path, stage);
    let mail = text(&options.mail, "mail")?;
    let machine = |resolvers: &str| {
        Machine::new(budget, &mail, resolvers, Listening::default())
            .map_err(|error| adapter("machine", error).into())
    };
    if asks {
        return machine(&text(&options.resolvers, "resolvers")?);
    }
    machine("nameserver 127.0.0.1\n")
}

struct Context<'a> {
    options: &'a Options,
    machine: Machine,
    store: Store<'a>,
}

impl<'a> Context<'a> {
    fn owner(&self) -> Result<Owner<'a>, Refusal> {
        let clock = network_time::usable(&self.options.time);
        Ok(Owner::open(self.store, Instant::now() + TIME, clock)?)
    }

    /// Look at the clock again, which may have become wrong since the
    /// command began.
    fn clock(&self) -> Result<(), Refusal> {
        if network_time::usable(&self.options.time) {
            Ok(())
        } else {
            Err(Refusal::clock())
        }
    }

    /// The store's server at `run`, and the version that this program needs.
    fn database<'b>(&'b self, run: &'b Path) -> (Database<'b>, u64) {
        let program = &self.options.database;
        (
            Database { program, run },
            self.store.schema.schema().version(),
        )
    }

    /// The store for a command that changes it, which no restore replaces
    /// while the lock is held.
    fn changing(&self) -> Result<(File, Owner<'a>), Refusal> {
        self.clock()?;
        let place = self.options.place()?;
        place.try_lock_shared().map_err(|_| {
            Refusal::new("store", "busy", "a restore is taking its place: try again")
        })?;
        Ok((place, self.owner()?))
    }

    fn accept_terms(&self) -> Result<Answer, Refusal> {
        let (_lock, mut owner) = self.changing()?;
        owner.accept_terms(&self.machine)?;
        Ok(format!(
            ",\"authority\":\"{}\"",
            json_text(&self.machine.acme.directory)
        )
        .into())
    }

    fn smart_host(&self, host: &str, port: &str, username: &str) -> Result<Answer, Refusal> {
        let port = port
            .parse()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| Refusal::new("arguments", "port", "it is 465 or 587 for most"))?;
        let input = input(MAX_SECRET)?;
        let end = input.iter().position(|byte| *byte == b'\n');
        let (password, certificates) = input.split_at(end.unwrap_or(input.len()));
        let password = password.strip_suffix(b"\r").unwrap_or(password);
        let certificates = certificates.trim_ascii();
        let certificates = (!certificates.is_empty()).then_some(certificates);

        // Named before anything is stored, so a refusal leaves nothing.
        let trial = SmartHost {
            host,
            port,
            username,
            password: "/password",
            authority: certificates.map(|_| "/authority"),
        };
        // Signing in may take longer than a connection to the store lasts, so
        // it holds neither one nor the lock. If the configuration is another
        // one afterwards, nothing is selected.
        let old = self.owner()?.selected()?;
        let text = edits::smart_host(&old.text, &trial)?;
        self.store
            .sign_in(&text, &self.machine, password, certificates)
            .map_err(|why| {
                Refusal::new("smart-host", why.code(), "the smart host was not changed")
            })?;
        let (_lock, mut owner) = self.changing()?;
        // `select` looks again. Found here, nothing is left behind.
        if !owner.selected()?.is(&old) {
            return Err(tddb::Failure::Superseded.into());
        }
        let password = owner.password(password)?;
        let authority = match certificates {
            Some(certificates) => Some(owner.authority(certificates)?),
            None => None,
        };
        let new = SmartHost {
            password: &password,
            authority: authority.as_deref(),
            ..trial
        };
        owner.select(&old, &edits::smart_host(&old.text, &new)?, &self.machine)?;
        Ok(",\"signed-in\":true".to_owned().into())
    }

    fn create_account(&self, address: &str, name: &str) -> Result<Answer, Refusal> {
        let domain = domain(address)?;
        let (_lock, mut owner) = self.changing()?;
        let old = owner.selected()?;
        if let Some(holder) = edits::owner(&old.text, address)? {
            return Err(self.taken(&old.text, holder)?);
        }
        let accounts = edits::accounts(&old.text)?;
        let first = accounts.first();
        if let (Some(first), true) = (first, edits::is_postmaster(address)?) {
            return Err(self.postmaster(&old.text, *first)?);
        }
        if accounts.len() == MAX_ACCOUNTS {
            return Err(Refusal::new(
                "configuration",
                "accounts",
                self.worded(format_args!(
                    "the server has {MAX_ACCOUNTS} accounts, the most it can have: address-add \
                     lets one of them receive for this address too"
                ))?,
            ));
        }
        self.room(&old.text, domain)?;
        let new = owner.new_account()?;
        let account = new.account;
        let text = edits::domain(&old.text, domain)?;
        let text = edits::edit(
            &text,
            &Edit::Create {
                account,
                identity: IdentityId::from_bytes(*account.as_bytes()),
                address,
                name,
                username: address,
            },
        )?;
        owner.create_account(&old, &text, &self.machine, &new)?;
        self.device(&mut owner, account, address, "td-mail")
            .map_err(|refusal| {
                let help = "the account was made, but not its password: do not repeat this, \
                            device-create ADDRESS LABEL makes one";
                Refusal::new(refusal.stage, refusal.code, help)
            })
    }

    /// Whether there may be another address, in `domain`.
    fn room(&self, configuration: &[u8], domain: &str) -> Result<(), Refusal> {
        let (code, help) = match edits::full(configuration, domain)? {
            None => return Ok(()),
            Some(Full::Domains) => (
                "domains",
                self.worded(format_args!(
                    "the server receives for {MAX_DOMAINS} domains, the most it can: a domain \
                     goes when address-remove takes its last address away"
                ))?,
            ),
            Some(Full::Addresses) => (
                "addresses",
                self.worded(format_args!(
                    "the server has {MAX_ALIASES} addresses, the most it can have: \
                     address-remove makes room"
                ))?,
            ),
        };
        Err(Refusal::new("configuration", code, help))
    }

    /// Why an address that `holder` has is not given to another account.
    fn taken(&self, configuration: &[u8], holder: AccountId) -> Result<Refusal, Refusal> {
        let help = first_address(configuration, holder, |first| {
            self.worded(format_args!(
                "the account {first} has this address: device-create makes another password \
                 for it, and address-remove takes a further address away from it"
            ))
        })?;
        let help = help.ok_or(edits::Error::Missing)??;
        Ok(Refusal::new("configuration", "exists", help))
    }

    /// Why nobody gets that address: `first` has the mail to it already.
    fn postmaster(&self, configuration: &[u8], first: AccountId) -> Result<Refusal, Refusal> {
        let help = first_address(configuration, first, |first| {
            self.worded(format_args!(
                "mail to postmaster goes to {first}, the account that was created first, at \
                 every domain that has an address here: nothing has to be made for it"
            ))
        })?;
        let help = help.ok_or(edits::Error::Missing)??;
        Ok(Refusal::new("configuration", "postmaster", help))
    }

    fn worded(&self, text: std::fmt::Arguments<'_>) -> Result<String, Refusal> {
        td_alloc::format_in(self.store.budget, text).map_err(|_| ports::Error::Capacity.into())
    }

    fn accounts(&self) -> Result<Answer, Refusal> {
        let selected = self.owner()?.selected()?;
        let mut fields = ",\"accounts\":[".to_owned();
        let mut comma = "";
        edits::addresses(&selected.text, |address, account| {
            let address = json_text(address);
            fields.push_str(&format!(
                "{comma}{{\"address\":\"{address}\",\"account\":\"{account}\"}}"
            ));
            comma = ",";
        })?;
        fields.push(']');
        Ok(fields.into())
    }

    /// Let the account of `address` receive what comes for `new` too.
    fn add_address(&self, address: &str, new: &str) -> Result<Answer, Refusal> {
        let domain = domain(new)?;
        let (_lock, mut owner) = self.changing()?;
        let old = owner.selected()?;
        let account = edits::owner(&old.text, address)?.ok_or_else(unknown)?;
        if let Some(holder) = edits::owner(&old.text, new)? {
            return Err(self.taken(&old.text, holder)?);
        }
        let accounts = edits::accounts(&old.text)?;
        if let (Some(first), true) = (accounts.first(), edits::is_postmaster(new)?) {
            return Err(self.postmaster(&old.text, *first)?);
        }
        self.room(&old.text, domain)?;
        let done = self.worded(format_args!(
            ",\"address\":\"{}\",\"account\":\"{account}\"",
            json_text(new)
        ))?;
        let text = edits::domain(&old.text, domain)?;
        let add = Edit::Alias {
            account,
            address: new,
            remove: false,
        };
        owner.select(&old, &edits::edit(&text, &add)?, &self.machine)?;
        Ok(done.into())
    }

    /// Let no account receive what comes for `address` from now on.
    fn remove_address(&self, address: &str) -> Result<Answer, Refusal> {
        let (_lock, mut owner) = self.changing()?;
        let old = owner.selected()?;
        let account = edits::owner(&old.text, address)?.ok_or_else(unknown)?;
        let name = edits::username(&old.text, account)?.ok_or(edits::Error::Missing)?;
        // So no account loses its last one either.
        if edits::same_address(&name, address)? {
            return Err(Refusal::new(
                "configuration",
                "first",
                "the account signs in and sends with this address, so it keeps it: answers to \
                 its mail would be refused",
            ));
        }
        let remove = Edit::Alias {
            account,
            address,
            remove: true,
        };
        let done = self.worded(format_args!(
            ",\"address\":\"{}\",\"account\":\"{account}\",\"new_mail\":\"refused\",\
             \"mail_here\":\"stays\"",
            json_text(address)
        ))?;
        let mut text = edits::edit(&old.text, &remove)?;
        if let Some(lines) = edits::unused_domain(&text, domain(address)?)? {
            text.drain(lines);
        }
        owner.select(&old, &text, &self.machine)?;
        Ok(done.into())
    }

    /// The account of `address`, which its operator knows it by.
    fn known(&self, owner: &mut Owner<'_>, address: &str) -> Result<AccountId, Refusal> {
        Ok(self.named(owner, address)?.0)
    }

    /// The account of `address`, and the name that it signs in with.
    fn named(&self, owner: &mut Owner<'_>, address: &str) -> Result<(AccountId, String), Refusal> {
        let selected = owner.selected()?;
        let account = edits::owner(&selected.text, address)?.ok_or_else(unknown)?;
        let name = edits::username(&selected.text, account)?.ok_or(edits::Error::Missing)?;
        Ok((account, name))
    }

    fn create_device(&self, address: &str, label: &str) -> Result<Answer, Refusal> {
        let (_lock, mut owner) = self.changing()?;
        let (account, name) = self.named(&mut owner, address)?;
        self.device(&mut owner, account, &name, label)
    }

    /// Make a password and show it, which nothing does again.
    fn device(
        &self,
        owner: &mut Owner<'_>,
        account: AccountId,
        username: &str,
        label: &str,
    ) -> Result<Answer, Refusal> {
        let new = owner
            .create_device(account, label)
            .map_err(|error| match error {
                tddb::Failure::Store(ports::Error::Quota) => Refusal::new(
                    "store",
                    "devices",
                    "the account has 256 passwords in use, the most it can have: device-list \
                     shows them, and device-revoke ends one",
                ),
                tddb::Failure::Store(ports::Error::Invalid) => Refusal::new(
                    "arguments",
                    "label",
                    "a label has at most 128 bytes and no control characters",
                ),
                error => error.into(),
            })?;
        let password = std::str::from_utf8(new.password()).map_err(|_| ports::Error::Corrupt)?;
        let host = self.machine.acme.names.first().map_or("", String::as_str);
        Ok(format!(
            ",\"account\":\"{account}\",\"device\":\"{}\",\
             \"well_known_url\":\"https://{host}/.well-known/jmap\",\
             \"username\":\"{}\",\"password\":\"{}\"",
            new.device_id(),
            json_text(username),
            json_text(password)
        )
        .into())
    }

    fn devices(&self, address: &str) -> Result<Answer, Refusal> {
        let mut owner = self.owner()?;
        let account = self.known(&mut owner, address)?;
        let mut fields = ",\"devices\":[".to_owned();
        for (index, device) in owner.devices(account)?.iter().enumerate() {
            if index > 0 {
                fields.push(',');
            }
            fields.push_str(&format!(
                "{{\"device\":\"{}\",\"label\":\"{}\",\"created\":\"{}\"",
                device.id,
                json_text(&device.label),
                date(device.created)
            ));
            if let Some(at) = device.revoked {
                fields.push_str(&format!(",\"revoked\":\"{}\"", date(at)));
            }
            fields.push('}');
        }
        fields.push(']');
        Ok(fields.into())
    }

    fn revoke_device(&self, address: &str, id: &str) -> Result<Answer, Refusal> {
        let id = DeviceId::parse(id)
            .map_err(|_| Refusal::new("arguments", "device", "device-list shows the names"))?;
        let (_lock, mut owner) = self.changing()?;
        let account = self.known(&mut owner, address)?;
        let revoked = owner.revoke_device(account, id)?;
        Ok(format!(",\"revoked\":{revoked}").into())
    }

    /// Announce to the servers that send to `domain` how safely they can.
    fn set_policy(&self, domain: &str, mode: &str, age: &str) -> Result<Answer, Refusal> {
        let mode = Mode::parse(mode).ok_or_else(|| {
            Refusal::new("arguments", "mode", "it is testing, enforce, none or off")
        })?;
        let age = match age {
            "" => None,
            age => {
                let age = age.parse().ok().filter(|age| u64::from(*age) <= MAX_AGE);
                Some(age.ok_or_else(|| {
                    Refusal::new(
                        "arguments",
                        "age",
                        "seconds, and at most a year of 31557600",
                    )
                })?)
            }
        };
        let (_lock, mut owner) = self.changing()?;
        let old = owner.selected()?;
        let text = edits::set_mta_sts(&old.text, domain, mode, age).map_err(|error| {
            let mut why = Refusal::from(error);
            if error == edits::Error::Missing {
                why.help = "no address here is in this domain: account-list shows all".into();
            }
            why
        })?;
        if mode != Mode::Off {
            self.may_announce(&mut owner, &old.text, domain, mode)?;
        }
        owner.select(&old, &text, &self.machine)?;
        let policies = owner.policies(&text, &self.machine)?;
        let mut policies = policies.iter();
        let shown = policies.find(|policy| policy.domain.eq_ignore_ascii_case(domain));
        let shown = match shown {
            Some(policy) => self.worded(format_args!(
                ",\"policy\":\"https://{}{}{}\",\"id\":\"{}\"",
                mta_sts::HOST,
                json_text(&policy.domain),
                mta_sts::PATH,
                policy.id
            ))?,
            None => String::new(),
        };
        let fields = self.worded(format_args!(
            ",\"domain\":\"{}\",\"mode\":\"{}\"{shown}",
            json_text(domain),
            mode.name()
        ))?;
        Ok(fields.into())
    }

    /// Whether `domain` can have a policy of this mode.
    fn may_announce(
        &self,
        owner: &mut Owner<'_>,
        configuration: &[u8],
        domain: &str,
        mode: Mode,
    ) -> Result<(), Refusal> {
        let asked =
            match self.machine.policy(self.store.budget, domain) {
                Err(ports::Error::Invalid) => return Err(Refusal::new(
                    "arguments",
                    "domain",
                    "with mta-sts. before it, it is no name that others can ask for: it is too \
                     long, or it ends in a number",
                )),
                asked => asked?,
            };
        if owner.certificate(&self.machine.certificate)?.is_none() {
            return Err(Refusal::new(
                "configuration",
                "terms",
                "a policy is served with a certificate of its own: accept-terms comes first",
            ));
        }
        let (mut others, mut before) = (0, None);
        edits::mta_sts(configuration, |other, mode| {
            if other.eq_ignore_ascii_case(domain) {
                before = Mode::parse(mode);
            } else {
                others += 1;
            }
            Ok(())
        })?;
        if others >= MAX_POLICIES {
            return Err(Refusal::new(
                "configuration",
                "policies",
                self.worded(format_args!(
                    "{MAX_POLICIES} domains have a policy, the most that can: off takes one away"
                ))?,
            ));
        }
        // Mail would stay away for as long as the policy is remembered.
        if mode == Mode::Enforce && before != Some(Mode::Enforce) {
            let now = owner.now()?;
            let own = owner.certificate(&asked.certificate)?;
            if !own.is_some_and(|own| own.generation > 0 && now < own.expires_ms) {
                return Err(Refusal::new(
                    "configuration",
                    "not-served",
                    "there is no certificate for this policy yet: set testing first, and \
                     enforce once status no longer names mta-sts and dns finds its records",
                ));
            }
        }
        Ok(())
    }

    fn repair(&self) -> Result<Answer, Refusal> {
        // The relay opens a closed route under any newer configuration.
        let (_lock, mut owner) = self.changing()?;
        let held = owner.queue()?.held;
        let old = owner.selected()?;
        owner.select(&old, &old.text, &self.machine)?;
        Ok(format!(",\"released\":{held}").into())
    }

    fn logs(&self, count: &str) -> Result<Answer, Refusal> {
        let count = match count {
            "" => LOGS,
            count => count
                .parse()
                .ok()
                .filter(|count| (1..=1000).contains(count))
                .ok_or_else(|| Refusal::new("arguments", "count", "from 1 to 1000"))?,
        };
        let mut fields = ",\"events\":[".to_owned();
        let events = self.owner()?.logged(count)?;
        for (index, logged) in events.iter().rev().enumerate() {
            if index > 0 {
                fields.push(',');
            }
            let (quote, event) = event(&logged.event);
            fields.push_str(&format!(
                "{{\"at\":\"{}\",\"service\":\"{}\",\"event\":{quote}{event}{quote}}}",
                date(logged.at),
                json_text(&logged.service)
            ));
        }
        fields.push(']');
        Ok(fields.into())
    }
}

/// A record of the log for the line of a command, and its quotes. What is
/// not one JSON value in plain characters is shown as text: a service that
/// was broken into may have written anything.
fn event(text: &str) -> (&'static str, Cow<'_, str>) {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let plain = text.bytes().all(|byte| (b' '..=b'~').contains(&byte));
    if plain && td_json::parse(text).is_ok() {
        ("", Cow::Borrowed(text))
    } else {
        ("\"", Cow::Owned(json_text(text)))
    }
}

fn unknown() -> Refusal {
    Refusal::new(
        "configuration",
        "missing",
        "no account has the address: account-list shows all",
    )
}

fn domain(address: &str) -> Result<&str, Refusal> {
    let (_, domain) = address
        .rsplit_once('@')
        .ok_or_else(|| Refusal::new("arguments", "address", "it has no @"))?;
    Ok(domain)
}

/// What `shown` makes of the address of `account` that the configuration
/// names first.
fn first_address<T>(
    configuration: &[u8],
    account: AccountId,
    shown: impl Fn(&str) -> T,
) -> Result<Option<T>, Refusal> {
    let mut first = None;
    edits::addresses(configuration, |address, of| {
        if first.is_none() && of == account {
            first = Some(shown(address));
        }
    })?;
    Ok(first)
}

/// A time as people read it.
fn date(ms: i64) -> String {
    td_civil::format_rfc3339_utc(ms.div_euclid(1000))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_store_that_needs_a_person_names_the_way_out() {
        let dir = td_fs::TempDir::new("mail-change").unwrap();
        let program = dir.path().join("database");
        for (version, migration, short, code, help, backup) in [
            (6, "refused", 5000, "no-room", "lacking: 5000", "more"),
            (6, "refused", 0, "refused", "rollback", "did not begin"),
            (6, "failed", 0, "failed", "rollback", "does not fit"),
            (6, "begun", 0, "stuck", "rollback", "half an hour"),
            (5, "none", 0, "older", "in between", "version to version"),
            (8, "none", 0, "newer", "update-from-source", "as new as"),
        ] {
            let script = format!(
                "#!/bin/sh\nprintf 'version {version}\\nmigration {migration}\\n\
                 migration_rows 1\\nmigration_rows_most 2\\nmigration_idle_ms 0\\n\
                 migration_short_bytes {short}\\n'\n"
            );
            std::fs::write(&program, script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&program, mode).unwrap();
            let database = Database {
                program: &program,
                run: dir.path(),
            };
            let place = schema_step::look(database, 7).unwrap();
            let why = Refusal::from(place);
            assert_eq!((why.stage, why.code), ("store", code));
            assert!(why.help.contains(help), "{}", why.help);
            assert!(why.help.contains(&format!("version {version}")));
            // Neither goes on by itself nor back with the system.
            let why = Refusal::unfit(place);
            assert!(why.help.contains(backup), "{}", why.help);
            assert_eq!((why.stage, why.code), ("store", code));
            assert!(why.help.contains(&format!("version {version}")));
            assert_eq!(why.help.contains("lacking: 5000"), short > 0);
            for not in ["rollback", "by itself", "update-from-source"] {
                assert!(!why.help.contains(not), "{}", why.help);
            }
        }
    }

    #[test]
    fn a_key_runs_the_commands_of_its_role_and_never_gives_options() {
        let words = |role, request| Options::requested(role, request).map(|options| options.words);
        let some = |words: &[&str]| Some(words.iter().map(|word| word.to_string()).collect());
        assert_eq!(words("backup", "backup"), some(&["backup"]));
        assert_eq!(words("backup", "status"), some(&["status"]));
        for request in [
            "",
            "restore",
            "backup now",
            "backup ",
            "status;restore",
            "--run /tmp backup",
        ] {
            assert_eq!(words("backup", request), None, "{request}");
        }
        for role in ["", "owner", "operator backup", "status"] {
            assert_eq!(words(role, "status"), None, "{role}");
        }
        assert_eq!(
            words("operator", "account-create a@b.test  Ann  B"),
            some(&["account-create", "a@b.test", "Ann", "B"])
        );
        let given = Options::requested("operator", "--run /tmp/x status");
        assert_eq!(
            given.map(|options| (options.run, options.words.first().cloned())),
            Some((PathBuf::from("/run/td-mta"), Some("--run".to_string())))
        );
    }

    #[test]
    fn whatever_a_service_logged_stays_one_value_of_the_answer() {
        let show = |text: &str| {
            let (quote, event) = event(text);
            format!("{quote}{event}{quote}")
        };
        let whole = r#"{"kind":"started","fields":[1,"a\"b"]}"#;
        assert_eq!(show(&format!("{whole}\n")), whole);
        for (text, shown) in [
            // Two records, and one that is none.
            ("{}\n{}\n", r#""{}\u000a{}""#),
            ("{\n}\n", r#""{\u000a}""#),
            (r#"{}},{"at":"#, r#""{}},{\"at\":""#),
            ("", r#""""#),
            // A terminal obeys both of these.
            ("\"\u{1b}[2J\"", r#""\"\u001b[2J\"""#),
            ("\"\u{9b}2J\"", r#""\"\u009b2J\"""#),
        ] {
            assert_eq!(show(text), shown);
            assert!(td_json::parse(shown).is_ok());
        }
    }

    #[test]
    fn only_one_whole_ed25519_key_may_pull_backups() {
        const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
        let line = format!("restrict,command=\"backup\" ssh-ed25519 {KEY}\n");
        for text in [
            format!("ssh-ed25519 {KEY}"),
            format!("ssh-ed25519  {KEY} me@there\r\n"),
        ] {
            assert_eq!(backup::key_line(&text), Some(line.clone()), "{text}");
        }
        for text in [
            String::new(),
            KEY.to_owned(),
            format!("ssh-rsa {KEY}"),
            format!("ssh-ed25519 {KEY}AAAA"),
            format!("ssh-ed25519 {}", KEY.replace("C3", "C4")),
            format!("ssh-ed25519 {KEY}\nssh-ed25519 {KEY}\n"),
            format!("command=\"sh\" ssh-ed25519 {KEY}"),
        ] {
            assert_eq!(backup::key_line(&text), None, "{text}");
        }
    }
}
