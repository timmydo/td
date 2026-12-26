#![forbid(unsafe_code)]
//! td-firstboot — mints this machine's identity into the persistent `/var`
//! subvolume, once, and reports on every later boot that it is unchanged.
//!
//! One read-only erofs image boots any number of machines, so a machine-id or SSH
//! host key baked into it would be shared by all of them. Those files live in
//! `/var`; the image's `/etc` reaches each through one reviewed symlink (the
//! `MUTABLE_ETC` table in `recipes/src/recipes/system-x86-64.rs`), which is what
//! keeps the tested read-only-`/etc` invariant true. This program owns only the
//! `/var` side — the image owns the names.
//!
//! Nothing here ever silently REPLACES an identity: a file that is present but
//! malformed is a hard error, because minting a new one over a bad read cannot be
//! noticed from outside. The Ed25519 key comes from `/bin/ssh-keygen` (td-ssh's key tool),
//! the one program in the image that already has the required key implementation, so this
//! crate stays dependency-free `std`; credential encryption shares td-secret's implementation.

// td-alloc's fallible growth, mounted by path as direct-rustc consumers
// mount it (td-alloc/DESIGN.md).
#[path = "../../td-alloc/src/lib.rs"]
#[allow(dead_code, reason = "td-firstboot formats and copies text through it")]
mod allocation;
#[path = "../../td-busd/src/app_policy.rs"]
#[allow(dead_code, reason = "shared immutable application assignments")]
mod app_policy;
mod application_runtime;
mod application_state;
mod cloud;
mod credentials;
#[path = "../../td-secret/src/crypto.rs"]
mod crypto;
mod cutover;
mod devbox;
#[path = "../../td-encoding/src/encoding.rs"]
#[allow(dead_code, reason = "td-firstboot decodes base64 alone")]
mod encoding;
#[path = "../../td-fido/src/fido_cbor.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_cbor;
#[path = "../../td-fido/src/fido_ctap.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_ctap;
#[path = "../../td-fido/src/fido_enroll.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_enroll;
#[path = "../../td-fido/src/fido_hid.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_hid;
#[path = "../../td-secret/src/fido_metadata.rs"]
#[allow(
    dead_code,
    reason = "shared token-protected store format and trusted release"
)]
mod fido_metadata;
// The Flathub declarations: the applications an install allocates for.
#[path = "../../engine/src/flathub_app.rs"]
#[allow(
    dead_code,
    reason = "firstboot names the Flathub declarations; td-app and td-jail use the rest"
)]
mod flathub_app;
mod hostname;
mod http;
mod login_directory;
#[path = "../../td-secret/src/login_state.rs"]
#[allow(
    dead_code,
    reason = "the shared login-state predicate also serves the record store, td-authd and td-login"
)]
mod login_state;
mod machineid;
mod metadata;
mod mounts;
mod primary_home;
mod primary_profile;
mod principal_store;
mod principals;
mod saved;
// td-fs's fixture guard, by the name td-secret's `#[path]` store tests use.
#[cfg(test)]
use td_fs as test_temp;
#[path = "../../td-secret/src/store.rs"]
#[allow(dead_code, reason = "the console and portal share store entry points")]
mod secret_store;
mod ssh_policy;
mod ssh_render;
#[path = "../../td-secret/src/tpm.rs"]
#[allow(
    dead_code,
    reason = "shared sealed-store format and root enrollment entry points"
)]
mod tpm;
// The workload account ledger: principal_store seeds it and allocates in it,
// the application policy reads it.
#[path = "../../engine/src/workload_accounts.rs"]
#[allow(
    dead_code,
    reason = "the ledger's readers share the file; firstboot uses its seed, reader, allocator, name forms and delegations"
)]
mod workload_accounts;
// The workload grant table: principal_store seeds it once.
#[path = "../../engine/src/workload_grants.rs"]
#[allow(
    dead_code,
    reason = "td-authd publishes from the table and td-jail reads manifests; firstboot seeds it"
)]
mod workload_grants;

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The markers the td-vmm boot oracle greps for. DUPLICATED as
/// `TD_FIRSTBOOT_NEW_MARKER` / `TD_FIRSTBOOT_STABLE_MARKER` /
/// `TD_FIRSTBOOT_HOST_KEY_PREFIX` in `recipes/src/shared.rs` — this crate is built
/// from its own source, so it cannot share the consts. The td-firstboot recipe's
/// unit tests read these literals back out of this file and assert they match, so
/// the two copies cannot drift.
const NEW_MARKER: &str = "TD-FIRSTBOOT-NEW-OK";
const STABLE_MARKER: &str = "TD-FIRSTBOOT-STABLE-OK";
const PRINCIPALS_MARKER: &str = "TD-PRINCIPALS-ENROLLED";
/// `allocate-application`'s reply, then a tab and the uid: td-authd's
/// application cache operation reads exactly this line.
const ALLOCATED_MARKER: &str = "TD-APPLICATION-ALLOCATED";
/// `allocate-workload`'s reply, then a tab and the uid.
const WORKLOAD_ALLOCATED_MARKER: &str = "TD-WORKLOAD-ALLOCATED";
/// `prepare-workload`'s reply, then a tab and the uid: td-authd's
/// workspace intake reads exactly this line.
const WORKLOAD_PREPARED_MARKER: &str = "TD-WORKLOAD-PREPARED";
/// `grant-table`'s replies, which td-authd's grant requests read exactly:
/// a listing's first line, then a tab and its row count and, for a
/// sandbox, a tab and its network, then one `ACCESS<TAB>PATH` line per
/// row; or one line saying what a change did, a network's `CHANGED` or
/// `UNCHANGED`.
const GRANTS_LISTED: &str = "TD-GRANTS";
const GRANT_ADDED: &str = "TD-GRANT-ADDED";
const GRANT_CHANGED: &str = "TD-GRANT-CHANGED";
const GRANT_UNCHANGED: &str = "TD-GRANT-UNCHANGED";
const GRANT_REVOKED: &str = "TD-GRANT-REVOKED";
/// A deleted sandbox's clear, then a tab and how many rows it took.
const GRANT_CLEARED: &str = "TD-GRANT-CLEARED";
const HOST_KEY_PREFIX: &str = "TD-FIRSTBOOT-HOSTKEY ";
/// `devbox-keys`'s two lines, each followed by `ssh-ed25519 BLOB`
/// (td-forge/DEVBOXES.md, "Provisioning"); DUPLICATED as the
/// `TD_DEVBOX_*_KEY_PREFIX` consts in `recipes/src/shared.rs`.
const DEVBOX_HOST_KEY_PREFIX: &str = "TD-DEVBOX-HOST-KEY ";
const DEVBOX_PUSH_KEY_PREFIX: &str = "TD-DEVBOX-PUSH-KEY ";
/// `metadata`'s line when a devbox kept the seed's keys, then
/// ` keys=N`; DUPLICATED as `TD_DEVBOX_KEPT_MARKER`.
const DEVBOX_KEPT_MARKER: &str = "TD-METADATA-KEPT devbox";
/// The host key's public half as the image names it, through its
/// reviewed `/etc` link.
const DEVBOX_HOST_KEY_PUB: &str = "/etc/ssh/ssh_host_ed25519_key.pub";
/// `render-primary-sshd`'s server form: the policy also names the root-owned
/// provisioned keys (td-svc/DESIGN.md §10, "Profiles").
const PROVISIONED_KEYS_FLAG: &str = "--provisioned-keys";

/// Where per-machine state lives. The recipe's `MUTABLE_ETC` table points every
/// persistent `/etc` symlink at this directory, and its unit tests read this
/// literal back out of this file to prove the two agree.
const DEFAULT_STATE_DIR: &str = "/var/lib/td";

/// td-ssh's key tool, used for generation and fingerprinting.
const DEFAULT_KEYGEN: &str = "/bin/ssh-keygen";

/// Paths relative to the state dir. Each is one entry in the recipe's table.
const MACHINE_ID: &str = "machine-id";
const HOSTNAME: &str = "hostname";
const HOSTNAME_DEFAULT: &str = "/etc/hostname-default";
const HOSTNAME_PROGRAM: &str = "/bin/hostname";
const HOST_KEY: &str = "ssh/ssh_host_ed25519_key";
const HOST_KEY_PUB: &str = "ssh/ssh_host_ed25519_key.pub";
const AUTHORIZED_KEYS: &str = "ssh/authorized_keys";

/// The real human configuration directory. Each application's
/// jail grants only its own child here, never the whole directory.
const APPLICATION_CONFIG_ROOT: &str = ".config";

/// One application's first configuration: enough for the program to
/// start and show the operator what to edit, never a credential that works.
struct ApplicationConfig {
    /// The application name, which is the `/bin` entry and the state directory.
    application: &'static str,
    /// The program inside the jail, which names the XDG configuration directory.
    program: &'static str,
    /// `(file name, contents)` under `.config/<program>/`, every one mode 0600.
    files: &'static [(&'static str, &'static str)],
}

const APPLICATION_CONFIGS: &[ApplicationConfig] = &[
    ApplicationConfig {
        application: "mail",
        program: "td-mail",
        files: &[("config.toml", MAIL_CONFIG)],
    },
    ApplicationConfig {
        application: "news",
        program: "td-news",
        files: &[("config.toml", NEWS_CONFIG)],
    },
];

/// td-mail starts offline from this and says so; the operator replaces the two
/// placeholders, binds a td-pass entry, and the client reads them when it next
/// starts, which is when the session runs `mail` from its terminal
/// (applications/updates.md#relaunching-a-shipped-application). The comments name no way to start
/// it: the administrative escape hatch is not a flow a shipped file may depend on (AGENTS.md), and
/// the file outlives any one way of starting the client.
const MAIL_CONFIG: &str = "\
# td-mail. Provisioned on first boot; edit freely, it is never rewritten.
# Paths are as the application sees them inside its jail. The client reads
# this file when it starts.

[account.main]
well_known_url = \"https://mail.example.com/.well-known/jmap\"
username = \"you@example.com\"
secret = \"td-pass\"
";

/// td-news needs at least one feed to start. These two public feeds are
/// shipped so the first window shows something rather than an error; it fetches them
/// when the session first runs `news`, never at boot outside an oracle's, and
/// the comment says how to stop it.
const NEWS_CONFIG: &str = "\
# td-news. Provisioned on first boot; edit freely, it is never rewritten.
# The client reads this file when it starts. The feeds below are public
# starting points: replace or delete them, and nothing is fetched until you
# name a feed of your own.

[[feed]]
name = \"LWN\"
url = \"https://lwn.net/headlines/rss\"

[[feed]]
name = \"Rust Blog\"
url = \"https://blog.rust-lang.org/feed.xml\"
";

/// Shipped into a fresh `authorized_keys` so the file exists (the daemon reads it
/// on every connection) while authorizing nobody. On a td image it serves no
/// account at all (td-login/TOKEN-LOGIN.md, "SSH").
const AUTHORIZED_KEYS_HEADER: &str = "\
# td authorized_keys - one public key per line.\n\
# This file is per-machine state under /var, reached through the\n\
# /etc/ssh/authorized_keys symlink. On a td image it admits no account: sshd\n\
# refuses root, every other account but the primary is locked, and the\n\
# primary uses its own boot-generated file. A root key here is live again\n\
# only if the machine rolls back to a deployment built before root was locked.\n";

/// Did this boot have to create the thing, or was it already there? One `Created`
/// anywhere makes the whole run a first boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Created,
    Present,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Created => "created",
            Outcome::Present => "present",
        }
    }
}

struct Config {
    state: PathBuf,
    keygen: String,
    /// Whether to insist the state directory is on a writable, non-volatile
    /// filesystem. On by default; `--state-dir` turns it off because an
    /// operator-named directory carries no implied mount to check.
    require_persistent: bool,
    /// The login user whose applications get a first configuration,
    /// or no selection when the invocation names none.
    applications: ApplicationSelection,
    enroll_principals: bool,
}

/// Where the applications' state lives and who owns it. The
/// provisioner runs as root at sysinit, so everything it creates here is
/// handed to this identity; the jail refuses state it does not own.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ApplicationHome {
    home: PathBuf,
    uid: u32,
    gid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApplicationSelection {
    None,
    Explicit(ApplicationHome),
    Primary,
}

impl ApplicationSelection {
    fn resolve(
        &self,
        load: impl FnOnce() -> std::io::Result<principals::primary_account::PrimaryAccount>,
    ) -> Result<Option<ApplicationHome>, Failure> {
        match self {
            Self::None => Ok(None),
            Self::Explicit(home) => Ok(Some(home.clone())),
            Self::Primary => {
                let account = load().map_err(|error| Failure::Failed(error.to_string()))?;
                Ok(Some(ApplicationHome {
                    home: account.home(),
                    uid: principals::primary_account::UID,
                    gid: principals::primary_account::UID,
                }))
            }
        }
    }
}

fn main() -> ExitCode {
    let admission = allocation::Alloc::UNLIMITED;
    let result =
        collect_args(&admission, std::env::args().skip(1)).and_then(|args| run(&admission, &args));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            emit_err(&format!("td-firstboot: {message}\n{}", usage()));
            ExitCode::from(2)
        }
        // A refused allocation carries no text of its own: it is reported
        // from static text, which needs none.
        Err(Failure::Failed(message)) if message.is_empty() => {
            emit_err("td-firstboot: allocation refused\n");
            ExitCode::FAILURE
        }
        Err(Failure::Failed(message)) => {
            emit_err(&format!("td-firstboot: {message}\n"));
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum Failure {
    /// Exit 2, the usage convention td-util and td-init already follow.
    Usage(String),
    Failed(String),
}

fn usage() -> String {
    format!(
        "usage: td-firstboot [provision] [--state-dir DIR] [--keygen PROGRAM] \
         [--application-primary | --application-home DIR --application-owner UID:GID] [--enroll-principals]\n  \
         provisions this machine's identity under {DEFAULT_STATE_DIR}: {MACHINE_ID}, \
         {HOST_KEY}(.pub), {AUTHORIZED_KEYS}; with an application selector, a first \
         configuration under DIR/{APPLICATION_CONFIG_ROOT}\n  \
         td-firstboot hostname prepares and activates the persistent hostname\n  \
         td-firstboot metadata applies an attached NoCloud seed's hostname and Ed25519 keys on a server, and keeps the keys on a devbox\n  \
         td-firstboot devbox-keys, as a devbox's primary account, makes its push key when absent and prints the host and push keys\n  \
         td-firstboot devbox-kvm grants a devbox's primary account a present /dev/kvm\n  \
         td-firstboot cloud-metadata applies the hostname and Ed25519 keys of the metadata service DMI names, once the network is up\n  \
         td-firstboot check-principals ROOT [--applications] validates staged deployment identities without writing; --applications requires ROOT's application declarations, which a root without it must lack\n  \
         td-firstboot check-primary-name ROOT NAME checks a proposed human name without writing\n  \
         td-firstboot stage-primary-name ROOT NAME OUT prepares new account tables without activating them\n  \
         td-firstboot ensure-login-directory ROOT creates an absent ROOT/var/lib/td/login, refuses an invalid one, and removes its tmp- entries\n  \
         td-firstboot check-login-directory ROOT checks ROOT/var/lib/td/login without writing\n  \
         td-firstboot render-primary-sshd [--provisioned-keys|--forge|--mail] ROOT publishes ROOT/{policy} for the validated primary account, then ROOT/{record} naming the console login state. The flags admit provisioned server keys. --forge adds the dedicated Git account and --mail the mail server's.\n  \
         td-firstboot console-login-state prints the current console login state for the greeter cutover\n  \
         td-firstboot prepare-primary-profile ROOT publishes the selected primary account and prepares its home before users start\n  \
         td-firstboot check-launch-session USER UID COMPOSITOR_UID verifies live reservations\n  \
         td-firstboot check-launch-application OWNER APP selects an enrolled active application UID\n  \
         td-firstboot allocate-application OWNER APP allocates a declared Flathub application's account when absent and prepares its home, cgroup and runtime directory\n  \
         td-firstboot allocate-workload OWNER sandbox|workspace NAME allocates a sandbox's or workspace's account when absent and prepares its home, a workspace's scratch tree and its cgroup\n  \
         td-firstboot prepare-workload OWNER sandbox|workspace NAME prepares a sandbox's or workspace's existing account's home, scratch tree and cgroup again, adding none\n  \
         td-firstboot grant-table OWNER list|grant|revoke|network|clear KIND NAME [ro|rw] [PATH|off|host] lists an account's directory grants and a sandbox's network, grants or revokes one of the human's directories, sets a sandbox's network, or clears every row of a deleted sandbox or workspace\n",
        policy = ssh_render::POLICY,
        record = cutover::RECORD,
    )
}

fn collect_args(
    admission: &allocation::Alloc,
    args: impl Iterator<Item = String>,
) -> Result<Vec<String>, Failure> {
    let mut words = Vec::new();
    for word in args {
        allocation::push_in(admission, &mut words, word)
            .map_err(|_| Failure::Failed(String::new()))?;
    }
    Ok(words)
}

fn run(admission: &allocation::Alloc, args: &[String]) -> Result<(), Failure> {
    run_with_primary(admission, args, principals::primary_account::load)
}

fn run_with_primary(
    admission: &allocation::Alloc,
    args: &[String],
    load: impl FnOnce() -> std::io::Result<principals::primary_account::PrimaryAccount>,
) -> Result<(), Failure> {
    let config = match parse_in(admission, args)? {
        Invocation::EnsureLoginDirectory(root) => {
            return login_directory::ensure(&root)
                .map_err(|reason| Failure::Failed(format!("login directory refused: {reason}")));
        }
        Invocation::CheckLoginDirectory(root) => {
            return login_directory::check(&root)
                .map_err(|reason| Failure::Failed(format!("login directory invalid: {reason}")));
        }
        Invocation::RenderPrimarySshd(root, provisioned) => {
            let primary = principals::primary_in_root(&root).map_err(Failure::Failed)?;
            ssh_render::boot_render(
                &root,
                primary.name(),
                Path::new(cutover::BOOT_ID),
                login_state::Owner::ROOT,
                provisioned,
            )
            .map_err(Failure::Failed)?;
            return Ok(());
        }
        Invocation::ConsoleLoginState => {
            let root = Path::new("/");
            let state = ssh_render::selected(root, login_state::Owner::ROOT);
            return emit_args(format_args!("{}\n", ssh_render::reduced(state).word()))
                .map_err(Failure::Failed);
        }
        Invocation::PreparePrimaryProfile(root) => {
            let home = primary_profile::prepare(&root).map_err(Failure::Failed)?;
            return emit(&format!("{home}\n")).map_err(Failure::Failed);
        }
        Invocation::Help => return emit(&usage()).map_err(Failure::Failed),
        Invocation::Hostname => return activate_hostname(),
        Invocation::Metadata => return apply_metadata(),
        Invocation::DevboxKeys => {
            return devbox::report(
                admission,
                DEFAULT_KEYGEN,
                Path::new(DEVBOX_HOST_KEY_PUB),
                (DEVBOX_HOST_KEY_PREFIX, DEVBOX_PUSH_KEY_PREFIX),
            )
            .map_err(Failure::Failed)
        }
        Invocation::DevboxKvm => {
            let granted = devbox::grant_kvm(
                admission,
                Path::new("/"),
                login_state::Owner::ROOT,
                Path::new(td_kvm_node::DEVICE),
            )
            .map_err(Failure::Failed)?;
            return emit(if granted {
                "td-firstboot: the primary account may open /dev/kvm\n"
            } else {
                "td-firstboot: no /dev/kvm to grant\n"
            })
            .map_err(Failure::Failed);
        }
        Invocation::CloudMetadata => return apply_cloud_metadata(admission),
        Invocation::CheckPrincipals(root, applications) => {
            let registry = principals::check_deployment(&root).map_err(Failure::Failed)?;
            let declarations =
                deployment_declarations(&root, applications).map_err(Failure::Failed)?;
            principal_store::check_accounts(&registry, declarations.as_ref())
                .map_err(Failure::Failed)?;
            return emit("TD-PRINCIPALS-CHECK-OK\n").map_err(Failure::Failed);
        }
        Invocation::CheckPrimaryName(root, name) => {
            principals::check_primary_name(&root, &name).map_err(Failure::Failed)?;
            return emit("TD-PRIMARY-NAME-CHECK-OK\n").map_err(Failure::Failed);
        }
        Invocation::StagePrimaryName(root, name, output) => {
            principals::stage_primary_name(&root, &name, &output).map_err(Failure::Failed)?;
            return emit("TD-PRIMARY-NAME-STAGED\n").map_err(Failure::Failed);
        }
        Invocation::CheckLaunchSession(user, owner, compositor) => {
            principal_store::check_launch_session(&user, owner, compositor)
                .map_err(Failure::Failed)?;
            return emit("TD-LAUNCH-SESSION-CHECK-OK\n").map_err(Failure::Failed);
        }
        Invocation::CheckLaunchApplication(owner, name) => {
            let uid =
                principal_store::check_launch_application(owner, &name).map_err(Failure::Failed)?;
            return emit(&format!("TD-LAUNCH-APPLICATION-CHECK-OK\t{uid}\n"))
                .map_err(Failure::Failed);
        }
        Invocation::AllocateApplication(owner, name) => {
            // The human's session runs: nothing of the human's is migrated,
            // and a running instance's delegation is kept as it is. A new
            // row refuses what another account left behind.
            let uid = principal_store::allocate_application(
                owner,
                &name,
                application_runtime::delegated_uids,
                |uid, fresh| {
                    application_state::create(admission, &name, uid, fresh)?;
                    application_runtime::ensure(
                        admission,
                        uid,
                        fresh,
                        workload_accounts::Kind::Application,
                    )
                },
            )
            .map_err(Failure::Failed)?;
            return emit_args(format_args!("{ALLOCATED_MARKER}\t{uid}\n")).map_err(Failure::Failed);
        }
        Invocation::AllocateWorkload(owner, kind, name) => {
            // An empty home of its own, a workspace's scratch tree and its
            // delegation; /sys/fs/cgroup is volatile, so the root launch
            // that runs it ensures the delegation again each boot.
            let uid = principal_store::allocate_workload(
                admission,
                owner,
                kind,
                &name,
                application_runtime::delegated_uids,
                application_runtime::idle_accounts(),
                |uid, fresh| {
                    application_state::create_workload(admission, kind, uid, fresh)?;
                    application_runtime::ensure(admission, uid, fresh, kind)
                },
            )
            .map_err(Failure::Failed)?;
            // Written as it is formatted: once the account is allocated,
            // no allocation can fail its reply.
            return emit_args(format_args!("{WORKLOAD_ALLOCATED_MARKER}\t{uid}\n"))
                .map_err(Failure::Failed);
        }
        Invocation::PrepareWorkload(owner, kind, name) => {
            // A launch's: the row must exist; its home's and scratch
            // tree's modes and its delegation, which the volatile hierarchy
            // loses at shutdown, are made again.
            let uid = principal_store::prepare_workload(admission, owner, kind, &name, |uid| {
                application_state::create_workload(admission, kind, uid, false)?;
                application_runtime::ensure(admission, uid, false, kind)
            })
            .map_err(Failure::Failed)?;
            // As `allocate-workload`'s, written as it is formatted.
            return emit_args(format_args!("{WORKLOAD_PREPARED_MARKER}\t{uid}\n"))
                .map_err(Failure::Failed);
        }
        Invocation::GrantTable(owner, kind, name, verb) => {
            let reply =
                principal_store::grant_table(owner, kind, &name, &verb).map_err(Failure::Failed)?;
            return emit_args(format_args!("{reply}")).map_err(Failure::Failed);
        }
        Invocation::Provision(config) => config,
    };
    let applications = config.applications.resolve(load)?;
    let plan = Plan::of(&config);

    // The mount point the state dir lives on, when we checked for one. It bounds
    // the directory fsyncs below: there is no point (and on the read-only erofs
    // root, no ability) to fsync above it.
    let boundary = if config.require_persistent {
        Some(check_persistent(&config.state)?)
    } else {
        emit_err(&format!(
            "td-firstboot: state dir {} given explicitly; not checking that it is a \
             persistent mount\n",
            config.state.display()
        ));
        None
    };

    // 0755 on the state root, 0711 on the key directory: traversable but NOT
    // listable. 0700 would be tighter and wrong — the public host key is meant to
    // be readable (an operator reads its fingerprint, and /etc/rootcheck proves an
    // unprivileged read of the .pub succeeds while the private key's fails), and
    // without the directory's x bit no unprivileged process can reach either file
    // whatever their own modes say. Secrecy here is the FILE modes' job: 0600 on
    // the private key and on authorized_keys. Both directories are created by this
    // process running as root at sysinit, so they are root-owned with no chown.
    make_dir(&config.state, 0o755)?;
    make_dir(&plan.key_dir, 0o711)?;
    // `write_durably` fsyncs each file's OWN directory, which persists that file's
    // entry — but not the entries for the directories we just created. On a fresh
    // @var both /var/lib and /var/lib/td are new, so without this a power loss
    // right after the marker below could lose the whole tree and mint a different
    // machine on the next boot.
    sync_directories(&plan.key_dir, boundary.as_deref())?;

    if config.enroll_principals {
        let desired = principals::Registry::load().map_err(Failure::Failed)?;
        principal_store::provision(&desired).map_err(Failure::Failed)?;
        principal_store::prepare_broker_runtimes(&desired).map_err(Failure::Failed)?;
        principal_store::prepare_portal_runtimes(&desired).map_err(Failure::Failed)?;
        principal_store::prepare_notebooks(&desired).map_err(Failure::Failed)?;
        // The runtime account's store and delegation, before anything runs
        // as it: root's runtime-cache operation is its only door.
        principal_store::prepare_runtime_store().map_err(Failure::Failed)?;
        application_runtime::prepare_runtime_account().map_err(Failure::Failed)?;
        credentials::isolate_stores(&config.state, &desired)?;
        // The active applications: each the image declares whose account the
        // ledger, published above, holds. Only one of the carried block gets the human's legacy state; an installed one
        // gets the install's home (application_state::prepare).
        let policy = app_policy::load().map_err(Failure::Failed)?;
        let owner = policy.owner();
        for declaration in policy.declarations().rows() {
            let name = &declaration.application;
            let Some(uid) = policy.account(name) else {
                continue;
            };
            let former = applications
                .as_ref()
                .filter(|home| home.uid == owner)
                .ok_or_else(|| {
                    Failure::Failed(
                        "active application lacks its configured human migration home".into(),
                    )
                })?;
            application_state::prepare(admission, former, name, uid).map_err(Failure::Failed)?;
            application_runtime::prepare(admission, uid).map_err(Failure::Failed)?;
            emit(&format!(
                "TD-APPLICATION-STATE-READY owner={owner} app={name} uid={uid}\n"
            ))
            .map_err(Failure::Failed)?;
        }
        emit(&format!("{PRINCIPALS_MARKER}\n")).map_err(Failure::Failed)?;
    }

    let machine_id = provision_machine_id(&plan.machine_id)?;
    let (host_key, fingerprint) = provision_host_key(&config, &plan)?;
    let authorized = provision_authorized_keys(&plan.authorized_keys)?;

    // One greppable line per managed file, so a console log says which of them
    // this boot had to create.
    emit_err(&format!(
        "td-firstboot: machine-id {}\ntd-firstboot: host key {} {fingerprint}\n\
         td-firstboot: authorized_keys {}\n",
        machine_id.name(),
        host_key.name(),
        authorized.name(),
    ));

    let first_boot = [machine_id, host_key, authorized].contains(&Outcome::Created);
    emit(&format!(
        "{HOST_KEY_PREFIX}{fingerprint}\n{}\n",
        if first_boot {
            NEW_MARKER
        } else {
            STABLE_MARKER
        }
    ))
    .map_err(Failure::Failed)?;

    // Template errors do not change machine identity or fail unrelated services.
    // Active-account ownership preparation above must succeed before enrollment
    // is reported; template provisioning does not substitute for that boundary.
    if let Some(applications) = &applications {
        match provision_applications(applications) {
            Ok(outcomes) => {
                for (application, outcome) in outcomes {
                    emit_err(&format!(
                        "td-firstboot: application {application} configuration {}\n",
                        outcome.name()
                    ));
                }
            }
            Err(Failure::Failed(reason) | Failure::Usage(reason)) => emit_err(&format!(
                "td-firstboot: application configuration not provisioned: {reason}\n"
            )),
        }
    }
    Ok(())
}

/// The application declarations a staged deployment root carries, read as
/// the live loader reads them but under the staged tree's owner. A desktop
/// (`expected`) must carry them; a server declares none and must lack the
/// file, so neither profile passes on a file it should not have.
fn deployment_declarations(
    root: &Path,
    expected: bool,
) -> Result<Option<app_policy::Declarations>, String> {
    let etc = root.join("etc");
    let name = Path::new(app_policy::PATH)
        .file_name()
        .ok_or("bus policy has no filename")?;
    match std::fs::symlink_metadata(etc.join(name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !expected => return Ok(None),
        Err(error) => return Err(format!("inspect the bus application policy: {error}")),
        Ok(_) if !expected => {
            return Err("a deployment without applications carries application declarations".into())
        }
        Ok(_) => {}
    }
    let metadata = std::fs::symlink_metadata(&etc)
        .map_err(|error| format!("inspect {}: {error}", etc.display()))?;
    app_policy::load_declarations_from(&etc, (metadata.uid(), metadata.gid())).map(Some)
}

/// What an argv asked for.
enum Invocation {
    Help,
    Hostname,
    Metadata,
    DevboxKeys,
    DevboxKvm,
    CloudMetadata,
    /// A staged root, and whether it must declare applications (a
    /// desktop's) or must not (a server's).
    CheckPrincipals(PathBuf, bool),
    CheckPrimaryName(PathBuf, String),
    StagePrimaryName(PathBuf, String, PathBuf),
    PreparePrimaryProfile(PathBuf),
    EnsureLoginDirectory(PathBuf),
    CheckLoginDirectory(PathBuf),
    RenderPrimarySshd(PathBuf, ssh_policy::Provisioned),
    ConsoleLoginState,
    CheckLaunchSession(String, u32, u32),
    CheckLaunchApplication(u32, String),
    AllocateApplication(u32, String),
    /// A workload account's allocation: the session owner, the kind and
    /// the name.
    AllocateWorkload(u32, workload_accounts::Kind, String),
    /// A launch's preparation of an existing workload account: the session
    /// owner, the kind and the name.
    PrepareWorkload(u32, workload_accounts::Kind, String),
    /// A grant request: the session owner, and the account and verb.
    GrantTable(
        u32,
        workload_accounts::Kind,
        String,
        principal_store::GrantVerb,
    ),
    Provision(Config),
}

/// `grant-table OWNER list KIND NAME`, `grant-table OWNER grant KIND NAME
/// ro|rw PATH`, `grant-table OWNER revoke KIND NAME PATH`, `grant-table
/// OWNER network KIND NAME off|host` or `grant-table OWNER clear KIND
/// NAME`, td-authd's grant requests and its workload deletion. The
/// path's rules and which kinds take which verb are the table writer's,
/// checked when it is changed.
fn grant_table_invocation(
    admission: &allocation::Alloc,
    args: &[String],
) -> Result<Invocation, Failure> {
    let usage = || {
        Failure::Usage(
            "grant-table requires OWNER list KIND NAME, OWNER grant KIND NAME ro|rw PATH, \
             OWNER revoke KIND NAME PATH, OWNER network KIND NAME off|host or \
             OWNER clear KIND NAME"
                .into(),
        )
    };
    let [_, owner, verb, kind, name, rest @ ..] = args else {
        return Err(usage());
    };
    let uid = session_owner(owner).ok_or_else(|| Failure::Usage("invalid grant owner".into()))?;
    let kind = workload_accounts::Kind::parse(kind)
        .ok_or_else(|| Failure::Usage("invalid grant account kind".into()))?;
    if !workload_accounts::valid_name(name) {
        return Err(Failure::Usage("invalid grant account name".into()));
    }
    let verb = match (verb.as_str(), rest) {
        ("list", []) => principal_store::GrantVerb::List,
        ("grant", [access, path]) => principal_store::GrantVerb::Grant(
            workload_grants::Access::parse(access).ok_or_else(usage)?,
            operand(admission, path)?,
        ),
        ("revoke", [path]) => principal_store::GrantVerb::Revoke(operand(admission, path)?),
        ("network", [network]) => principal_store::GrantVerb::Network(
            workload_grants::Network::parse(network).ok_or_else(usage)?,
        ),
        ("clear", []) => principal_store::GrantVerb::Clear,
        _ => return Err(usage()),
    };
    Ok(Invocation::GrantTable(
        uid,
        kind,
        operand(admission, name)?,
        verb,
    ))
}

/// `allocate-workload OWNER KIND NAME` or `prepare-workload OWNER KIND
/// NAME`: a canonical session owner, a known kind and a name in the
/// ledger's grammar. Which kinds are allocated or prepared is
/// `principal_store`'s rule: a sandbox's or a workspace's account.
fn workload_invocation(
    admission: &allocation::Alloc,
    args: &[String],
) -> Result<Invocation, Failure> {
    let [verb, owner, kind, name] = args else {
        return Err(Failure::Usage(
            "allocate-workload and prepare-workload require OWNER KIND NAME".into(),
        ));
    };
    let uid =
        session_owner(owner).ok_or_else(|| Failure::Usage("invalid workload owner".into()))?;
    let kind = workload_accounts::Kind::parse(kind)
        .ok_or_else(|| Failure::Usage("invalid workload account kind".into()))?;
    if !workload_accounts::valid_name(name) {
        return Err(Failure::Usage("invalid workload account name".into()));
    }
    let name = operand(admission, name)?;
    match verb.as_str() {
        "allocate-workload" => Ok(Invocation::AllocateWorkload(uid, kind, name)),
        "prepare-workload" => Ok(Invocation::PrepareWorkload(uid, kind, name)),
        _ => Err(Failure::Usage("unknown workload verb".into())),
    }
}

/// A session owner's uid as td-authd spells it: canonical decimal in the
/// human range.
fn session_owner(owner: &str) -> Option<u32> {
    if owner.starts_with('0') || !owner.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    owner
        .parse::<u32>()
        .ok()
        .filter(|uid| (1000..=65533).contains(uid))
}

/// Wire reply printed by grant-table for td-authd.
impl std::fmt::Display for principal_store::GrantReply {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use principal_store::{GrantReply, NetworkChange};
        use workload_grants::Change;
        match self {
            GrantReply::List {
                directories,
                network,
            } => {
                write!(out, "{GRANTS_LISTED}\t{}", directories.len())?;
                if let Some(network) = network {
                    write!(out, "\t{}", network.as_str())?;
                }
                writeln!(out)?;
                for directory in directories {
                    writeln!(out, "{}\t{}", directory.access.as_str(), directory.path)?;
                }
                Ok(())
            }
            GrantReply::Granted(Change::Added) => writeln!(out, "{GRANT_ADDED}"),
            GrantReply::Granted(Change::Changed)
            | GrantReply::Networked(NetworkChange::Changed) => writeln!(out, "{GRANT_CHANGED}"),
            GrantReply::Granted(Change::Unchanged)
            | GrantReply::Networked(NetworkChange::Unchanged) => writeln!(out, "{GRANT_UNCHANGED}"),
            GrantReply::Revoked => writeln!(out, "{GRANT_REVOKED}"),
            GrantReply::Cleared(count) => writeln!(out, "{GRANT_CLEARED}\t{count}"),
        }
    }
}

/// A decimal uid or a delegation name fits 32 ASCII bytes, including its prefix.
fn account_component(
    buffer: &mut [u8; 32],
    value: impl std::fmt::Display,
) -> std::io::Result<&str> {
    allocation::format_into(buffer, format_args!("{value}"))
        .map_err(|_| std::io::ErrorKind::InvalidData.into())
}

fn operand(admission: &allocation::Alloc, value: &str) -> Result<String, Failure> {
    allocation::string_in(admission, value).map_err(|_| Failure::Failed(String::new()))
}

fn parse_in(admission: &allocation::Alloc, args: &[String]) -> Result<Invocation, Failure> {
    for (verb, invocation) in [
        (
            "ensure-login-directory",
            Invocation::EnsureLoginDirectory as fn(PathBuf) -> Invocation,
        ),
        ("check-login-directory", Invocation::CheckLoginDirectory),
    ] {
        if args.first().is_some_and(|first| first == verb) {
            let [_, root] = args else {
                return Err(Failure::Usage(format!("{verb} requires ROOT")));
            };
            return Ok(invocation(PathBuf::from(root)));
        }
    }
    if args
        .first()
        .is_some_and(|verb| verb == "render-primary-sshd")
    {
        return match args {
            [_, flag, root] if flag == "--mail" => Ok(Invocation::RenderPrimarySshd(
                PathBuf::from(root),
                ssh_policy::Provisioned::Mail,
            )),
            [_, flag, root] if flag == "--forge" => Ok(Invocation::RenderPrimarySshd(
                PathBuf::from(root),
                ssh_policy::Provisioned::Forge,
            )),
            [_, root] if ![PROVISIONED_KEYS_FLAG, "--forge", "--mail"].contains(&root.as_str()) => {
                Ok(Invocation::RenderPrimarySshd(
                    PathBuf::from(root),
                    ssh_policy::Provisioned::No,
                ))
            }
            [_, flag, root] if flag == PROVISIONED_KEYS_FLAG => Ok(Invocation::RenderPrimarySshd(
                PathBuf::from(root),
                ssh_policy::Provisioned::Server,
            )),
            _ => Err(Failure::Usage(format!(
                "render-primary-sshd requires [{PROVISIONED_KEYS_FLAG}|--forge|--mail] ROOT"
            ))),
        };
    }
    if args
        .first()
        .is_some_and(|verb| verb == "console-login-state")
    {
        return if args.len() == 1 {
            Ok(Invocation::ConsoleLoginState)
        } else {
            Err(Failure::Usage(
                "console-login-state takes no operands".into(),
            ))
        };
    }
    if args
        .first()
        .is_some_and(|verb| verb == "prepare-primary-profile")
    {
        let [_, root] = args else {
            return Err(Failure::Usage(
                "prepare-primary-profile requires ROOT".into(),
            ));
        };
        return Ok(Invocation::PreparePrimaryProfile(PathBuf::from(root)));
    }
    if args
        .first()
        .is_some_and(|verb| verb == "stage-primary-name")
    {
        let [_, root, name, output] = args else {
            return Err(Failure::Usage(
                "stage-primary-name requires ROOT NAME OUT".into(),
            ));
        };
        return Ok(Invocation::StagePrimaryName(
            PathBuf::from(root),
            name.clone(),
            PathBuf::from(output),
        ));
    }
    if args
        .first()
        .is_some_and(|verb| verb == "check-primary-name")
    {
        let [_, root, name] = args else {
            return Err(Failure::Usage(
                "check-primary-name requires ROOT NAME".into(),
            ));
        };
        return Ok(Invocation::CheckPrimaryName(
            PathBuf::from(root),
            name.clone(),
        ));
    }
    if args.first().is_some_and(|arg| arg == "hostname") {
        return if args.len() == 1 {
            Ok(Invocation::Hostname)
        } else {
            Err(Failure::Usage("hostname takes no operands".into()))
        };
    }
    if args.first().is_some_and(|arg| arg == "metadata") {
        return if args.len() == 1 {
            Ok(Invocation::Metadata)
        } else {
            Err(Failure::Usage("metadata takes no operands".into()))
        };
    }
    if args.first().is_some_and(|arg| arg == "devbox-keys") {
        return if args.len() == 1 {
            Ok(Invocation::DevboxKeys)
        } else {
            Err(Failure::Usage(
                allocation::string_in(admission, "devbox-keys takes no operands")
                    .unwrap_or_default(),
            ))
        };
    }
    if args.first().is_some_and(|arg| arg == "devbox-kvm") {
        return if args.len() == 1 {
            Ok(Invocation::DevboxKvm)
        } else {
            Err(Failure::Usage(
                allocation::string_in(admission, "devbox-kvm takes no operands")
                    .unwrap_or_default(),
            ))
        };
    }
    if args.first().is_some_and(|arg| arg == "cloud-metadata") {
        return if args.len() == 1 {
            Ok(Invocation::CloudMetadata)
        } else {
            Err(Failure::Usage("cloud-metadata takes no operands".into()))
        };
    }
    for (verb, invocation) in [
        (
            "check-launch-application",
            Invocation::CheckLaunchApplication as fn(u32, String) -> Invocation,
        ),
        ("allocate-application", Invocation::AllocateApplication),
    ] {
        if args.first().is_some_and(|first| first == verb) {
            let [_, owner, name] = args else {
                return Err(Failure::Usage(format!("{verb} requires OWNER APP")));
            };
            let uid = session_owner(owner)
                .ok_or_else(|| Failure::Usage("invalid application owner".into()))?;
            if name.len() > 64
                || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                || !name.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
                })
            {
                return Err(Failure::Usage("invalid application identity".into()));
            }
            return Ok(invocation(uid, operand(admission, name)?));
        }
    }

    if args.first().is_some_and(|first| first == "grant-table") {
        return grant_table_invocation(admission, args);
    }
    if args
        .first()
        .is_some_and(|first| first == "allocate-workload" || first == "prepare-workload")
    {
        return workload_invocation(admission, args);
    }

    if args
        .first()
        .is_some_and(|verb| verb == "check-launch-session")
    {
        let [_, user, owner, compositor] = args else {
            return Err(Failure::Usage(
                "check-launch-session requires USER UID COMPOSITOR_UID".into(),
            ));
        };
        let number = |text: &str, range: std::ops::RangeInclusive<u32>| {
            let value = text
                .parse::<u32>()
                .map_err(|_| Failure::Usage("invalid launch uid".into()))?;
            if !range.contains(&value) || value.to_string() != text {
                return Err(Failure::Usage("noncanonical launch uid".into()));
            }
            Ok(value)
        };
        // Any launch-session account's name, which td-login refuses with a
        // leading hyphen. td-authd terminal-serve, the only caller, names
        // only the primary account, whose rule (a leading letter) is narrower.
        if user.is_empty()
            || user.starts_with('-')
            || user.len() > 32
            || !user
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        {
            return Err(Failure::Usage("invalid launch user".into()));
        }
        return Ok(Invocation::CheckLaunchSession(
            user.clone(),
            number(owner, 1000..=65533)?,
            number(compositor, 1..=999)?,
        ));
    }
    if args.first().is_some_and(|verb| verb == "check-principals") {
        let (root, applications) =
            match args {
                [_, root] => (root, false),
                [_, root, flag] if flag == "--applications" => (root, true),
                _ => return Err(Failure::Usage(
                    "check-principals requires one deployment root and optionally --applications"
                        .into(),
                )),
            };
        return Ok(Invocation::CheckPrincipals(
            PathBuf::from(root),
            applications,
        ));
    }
    let mut state: Option<PathBuf> = None;
    let mut enroll_principals = false;
    let mut keygen = DEFAULT_KEYGEN.to_string();
    let mut application_home: Option<PathBuf> = None;
    let mut application_owner: Option<(u32, u32)> = None;
    let mut application_primary = false;
    let mut rest = args;
    // `provision` is accepted (and is the default) so the inittab line can name
    // what it does, and so a second mode could be added without changing it.
    if let Some(first) = rest.first() {
        if first == "provision" {
            rest = rest.get(1..).unwrap_or(&[]);
        }
    }
    let mut index = 0;
    while let Some(flag) = rest.get(index) {
        match flag.as_str() {
            "--application-primary" => {
                if application_primary {
                    return Err(Failure::Usage("duplicate --application-primary".into()));
                }
                application_primary = true;
                index += 1;
                continue;
            }
            "--enroll-principals" => {
                if enroll_principals {
                    return Err(Failure::Usage("duplicate --enroll-principals".into()));
                }
                enroll_principals = true;
                index += 1;
                continue;
            }
            // Every other flag that does not end the parse takes a value, so the stride
            // below is unconditional.
            "--state-dir" | "--keygen" | "--application-home" | "--application-owner" => {
                let Some(value) = rest.get(index + 1) else {
                    return Err(Failure::Usage(format!("flag `{flag}` needs a value")));
                };
                match flag.as_str() {
                    "--state-dir" => state = Some(PathBuf::from(value)),
                    "--keygen" => keygen = value.clone(),
                    "--application-home" => application_home = Some(PathBuf::from(value)),
                    "--application-owner" => application_owner = Some(parse_owner(value)?),
                    other => return Err(Failure::Usage(format!("unknown argument `{other}`"))),
                }
            }
            "-h" | "--help" => return Ok(Invocation::Help),
            other => return Err(Failure::Usage(format!("unknown argument `{other}`"))),
        }
        index += 2;
    }
    if application_primary && (application_home.is_some() || application_owner.is_some()) {
        return Err(Failure::Usage(
            "--application-primary cannot mix with --application-home or --application-owner"
                .into(),
        ));
    }
    // The pair is one fact — whose applications, and where — so half of it is
    // a usage error rather than a default the other half silently supplies.
    let applications = match (application_home, application_owner) {
        // Absolute, as the jail requires of its own state root: sysinit's
        // working directory is not somewhere to provision by accident.
        (Some(home), Some(_)) if !home.is_absolute() => {
            return Err(Failure::Usage(format!(
                "--application-home must be absolute, not `{}`",
                home.display()
            )))
        }
        // A trailing slash, `.` or `..` makes the kernel resolve the last
        // name as a directory, following a link there past `O_NOFOLLOW`; the
        // open below refuses a link only if the path ends in the name itself.
        (Some(home), Some(_)) if ends_past_its_last_name(&home) => {
            return Err(Failure::Usage(format!(
                "--application-home must end in its last name, not `/`, `.` or `..`: `{}`",
                home.display()
            )))
        }
        (Some(home), Some((uid, gid))) => {
            ApplicationSelection::Explicit(ApplicationHome { home, uid, gid })
        }
        (None, None) if application_primary => ApplicationSelection::Primary,
        (None, None) => ApplicationSelection::None,
        _ => {
            return Err(Failure::Usage(
                "--application-home and --application-owner come together".to_string(),
            ))
        }
    };
    if enroll_principals && state.is_some() {
        return Err(Failure::Usage(
            "principal enrollment requires the persistent default state directory".into(),
        ));
    }
    Ok(Invocation::Provision(Config {
        require_persistent: state.is_none(),
        state: state.unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR)),
        keygen,
        applications,
        enroll_principals,
    }))
}

/// Whether a path's last component is not its last name: a trailing `/`,
/// `/.` or `/..` has the kernel resolve the name before it as a directory,
/// following a link there, which `O_NOFOLLOW` only refuses of the final
/// component. `Path::components` cannot answer this: it drops a `.` that is
/// not the first component.
fn ends_past_its_last_name(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.ends_with(b"/") || bytes.ends_with(b"/.") || bytes.ends_with(b"/..")
}

/// `UID:GID`, both decimal, neither root: the applications belong to the
/// login user, and a root-owned state tree is one the jail refuses anyway.
fn parse_owner(value: &str) -> Result<(u32, u32), Failure> {
    let usage = || Failure::Usage(format!("--application-owner takes UID:GID, not `{value}`"));
    let (uid, gid) = value.split_once(':').ok_or_else(usage)?;
    let uid: u32 = uid.parse().map_err(|_| usage())?;
    let gid: u32 = gid.parse().map_err(|_| usage())?;
    if uid == 0 || gid == 0 {
        return Err(Failure::Usage(
            "--application-owner must name an unprivileged identity".to_string(),
        ));
    }
    // `(uid_t)-1` tells chown to leave that id as it is: a directory handed
    // to it would stay root's, and nothing after would say so.
    if uid == u32::MAX || gid == u32::MAX {
        return Err(Failure::Usage(
            "--application-owner must name an identity, not the leave-unchanged sentinel"
                .to_string(),
        ));
    }
    Ok((uid, gid))
}

/// A first configuration for each application, under the login
/// user's td-jail state root, created once and owned by the user.
///
/// Every directory is 0700 and every file 0600, the shape td-jail requires of
/// state it binds. This runs as root, so ownership is handed over through
/// each directory's and file's own descriptor before anything is published
/// under a pathname the user could swap: a file is chowned before the rename
/// that makes it visible, and a directory through a descriptor opened without
/// following a link. A file that exists is left exactly as it is, whatever it
/// says: the operator's edits are the point, and "provision" must never mean
/// "reset". A home that is absent, a link, not a directory, or not the user's
/// is reported and skipped during this optional template step. Activated
/// account ownership preparation is separate and must succeed before the
/// enrollment marker or any dependent application launch.
fn provision_applications(
    owner: &ApplicationHome,
) -> Result<Vec<(&'static str, Outcome)>, Failure> {
    let configs = APPLICATION_CONFIGS;
    let home = match open_directory(&owner.home) {
        Ok(home) => home,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            emit_err(&format!(
                "td-firstboot: application home {} is absent; no application configuration provisioned\n",
                owner.home.display()
            ));
            return Ok(Vec::new());
        }
        Err(e) if matches!(e.raw_os_error(), Some(ENOTDIR | ELOOP)) => {
            emit_err(&format!(
                "td-firstboot: application home {} is a link or not a directory ({e}); no application configuration provisioned\n",
                owner.home.display()
            ));
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(Failure::Failed(format!(
                "open application home {}: {e}",
                owner.home.display()
            )))
        }
    };
    let metadata = home.metadata().map_err(|e| {
        Failure::Failed(format!(
            "stat application home {}: {e}",
            owner.home.display()
        ))
    })?;
    if (metadata.uid(), metadata.gid()) != (owner.uid, owner.gid) {
        emit_err(&format!(
            "td-firstboot: application home {} is owned by {}:{}, not {}:{}; no application configuration provisioned\n",
            owner.home.display(),
            metadata.uid(),
            metadata.gid(),
            owner.uid,
            owner.gid
        ));
        return Ok(Vec::new());
    }
    let configuration_path = owner.home.join(APPLICATION_CONFIG_ROOT);
    let configuration = owned_dir(&configuration_path, owner, &home)?;
    let mut outcomes = Vec::with_capacity(configs.len());
    for config in configs {
        let directory = configuration_path.join(config.program);
        let _program_dir = owned_dir(&directory, owner, &configuration)?;
        let mut outcome = Outcome::Present;
        for (name, contents) in config.files {
            let path = directory.join(name);
            if path_exists(&path)? {
                continue;
            }
            write_durably_owned(&path, contents.as_bytes(), 0o600, Some(owner))?;
            outcome = Outcome::Created;
        }
        outcomes.push((config.application, outcome));
    }
    Ok(outcomes)
}

/// Linux `open(2)` flags std does not name: refuse anything but a directory,
/// and refuse to follow a link at the final component. td targets x86-64,
/// where these are the generic values. The two errno values are what those
/// refusals come back as: not a directory, and a link where none may stand.
const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;
const ENOTDIR: i32 = 20;
const ELOOP: i32 = 40;

/// Open `path` as a directory, refusing a link standing in for one.
fn open_directory(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

/// A 0700 directory owned by the login user, created if absent, returned open
/// so its children can be persisted through it. Ownership and mode are applied
/// through the directory's own descriptor, so nothing a pathname could be
/// swapped for is ever chowned. An existing directory the user owns is left
/// exactly as it is, mode included: the jail, not this program, is its
/// authority once it exists. One owned 0:0 is this run's creation a moment
/// ago, or an earlier run's interrupted before the hand-over, and is handed
/// over now; any other owner, a link, or a non-directory is refused.
/// A created entry is fsynced through `parent`: `write_durably` persists a
/// file's own directory, but the tree above it would otherwise stay in page
/// cache.
fn owned_dir(
    path: &Path,
    owner: &ApplicationHome,
    parent: &std::fs::File,
) -> Result<std::fs::File, Failure> {
    let created = match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => {
            return Err(Failure::Failed(format!(
                "create {} (mode 700): {e}",
                path.display()
            )))
        }
    };
    let directory = open_directory(path).map_err(|e| {
        Failure::Failed(format!(
            "open {} as a directory without following a link: {e}",
            path.display()
        ))
    })?;
    let metadata = directory
        .metadata()
        .map_err(|e| Failure::Failed(format!("stat {}: {e}", path.display())))?;
    let (uid, gid) = (metadata.uid(), metadata.gid());
    if !created && (uid, gid) == (owner.uid, owner.gid) {
        return Ok(directory);
    }
    if !created && (uid, gid) != (0, 0) {
        return Err(Failure::Failed(format!(
            "{} is owned by {uid}:{gid}, neither {}:{} nor 0:0",
            path.display(),
            owner.uid,
            owner.gid
        )));
    }
    std::os::unix::fs::fchown(&directory, Some(owner.uid), Some(owner.gid)).map_err(|e| {
        Failure::Failed(format!(
            "chown {} to {}:{}: {e}",
            path.display(),
            owner.uid,
            owner.gid
        ))
    })?;
    // `DirBuilder::mode` is modulated by the umask; the jail insists on 0700.
    directory
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|e| Failure::Failed(format!("chmod {} to 700: {e}", path.display())))?;
    if created {
        parent.sync_all().map_err(|e| {
            Failure::Failed(format!(
                "fsync the directory holding {}: {e}",
                path.display()
            ))
        })?;
    }
    Ok(directory)
}

/// Every path this program manages, derived once.
struct Plan {
    key_dir: PathBuf,
    machine_id: PathBuf,
    host_key: PathBuf,
    host_key_pub: PathBuf,
    authorized_keys: PathBuf,
}

impl Plan {
    fn of(config: &Config) -> Plan {
        let host_key = config.state.join(HOST_KEY);
        Plan {
            // The key files all sit in one subdirectory; deriving it from the key
            // path keeps the two from disagreeing.
            key_dir: host_key
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| config.state.clone()),
            machine_id: config.state.join(MACHINE_ID),
            host_key,
            host_key_pub: config.state.join(HOST_KEY_PUB),
            authorized_keys: config.state.join(AUTHORIZED_KEYS),
        }
    }
}

/// Refuse to provision onto a filesystem that cannot keep what it is given. See
/// `mounts` for why this is worth a check of its own.
fn check_persistent(state: &Path) -> Result<PathBuf, Failure> {
    let mounts = std::fs::read_to_string("/proc/mounts")
        .map_err(|e| Failure::Failed(format!("read /proc/mounts: {e}")))?;
    let path = state.to_string_lossy();
    let Some(filesystem) = mounts::covering(&mounts, &path) else {
        return Err(Failure::Failed(format!(
            "no mount in /proc/mounts covers {path}, so there is nowhere to put this \
             machine's identity"
        )));
    };
    if filesystem.volatile() {
        return Err(Failure::Failed(format!(
            "{path} is on {} mounted at {} - a machine identity written there is \
             regenerated on every boot, which is not an identity. Mount persistent \
             storage there first",
            filesystem.fstype, filesystem.point
        )));
    }
    if !filesystem.writable {
        return Err(Failure::Failed(format!(
            "{path} is on {} mounted read-only at {} - the persistent subvolume is \
             not mounted",
            filesystem.fstype, filesystem.point
        )));
    }
    emit_err(&format!(
        "td-firstboot: state {path} on {} ({})\n",
        filesystem.fstype, filesystem.point
    ));
    Ok(PathBuf::from(filesystem.point))
}

/// fsync `deepest` and every ancestor up to and including `boundary` (the mount
/// point), so the directory entries themselves are on disk and not merely in page
/// cache. Without a boundary — an operator-named state dir — stop one level up,
/// which is as far as this program can claim anything about.
///
/// Cheap: on every boot after the first these are unchanged directories, and there
/// are four of them.
fn sync_directories(deepest: &Path, boundary: Option<&Path>) -> Result<(), Failure> {
    let mut directory = Some(deepest);
    // The chain is /var/lib/td/ssh -> /var; the cap is a backstop against a
    // pathological path rather than an expected limit.
    for _ in 0..32 {
        let Some(path) = directory else {
            return Ok(());
        };
        std::fs::File::open(path)
            .and_then(|handle| handle.sync_all())
            .map_err(|e| Failure::Failed(format!("fsync {}: {e}", path.display())))?;
        if Some(path) == boundary {
            return Ok(());
        }
        directory = match path.parent() {
            // Never walk past the boundary, and never to `/` — on td that is the
            // read-only erofs root, which has nothing to flush.
            Some(parent) if parent != Path::new("/") && !parent.as_os_str().is_empty() => {
                Some(parent)
            }
            _ => None,
        };
        if boundary.is_none() {
            return Ok(());
        }
    }
    Ok(())
}

fn read_hostname(path: &Path, owner: u32) -> Result<Option<hostname::Hostname>, Failure> {
    saved::read_hostname(path, owner).map_err(Failure::Failed)
}

fn provision_hostname(
    state: &Path,
    default: &Path,
    owner: u32,
) -> Result<hostname::Hostname, Failure> {
    if let Some(name) = read_hostname(state, owner)? {
        return Ok(name);
    }
    let name = read_hostname(default, owner)?.ok_or_else(|| {
        Failure::Failed(format!("missing hostname default {}", default.display()))
    })?;
    saved::write_hostname(state, &name).map_err(Failure::Failed)?;
    Ok(name)
}

fn activate_hostname() -> Result<(), Failure> {
    let state = Path::new(DEFAULT_STATE_DIR);
    let boundary = check_persistent(state)?;
    make_dir(state, 0o755)?;
    sync_directories(state, Some(&boundary))?;
    let name = provision_hostname(&state.join(HOSTNAME), Path::new(HOSTNAME_DEFAULT), 0)?;
    set_kernel_hostname(&name)?;
    emit(&format!("TD-HOSTNAME-READY {}\n", name.name())).map_err(Failure::Failed)
}

/// `name` as the kernel's hostname, read back.
fn set_kernel_hostname(name: &hostname::Hostname) -> Result<(), Failure> {
    let status = std::process::Command::new(HOSTNAME_PROGRAM)
        .arg(name.name())
        .status()
        .map_err(|error| Failure::Failed(format!("set installed hostname: {error}")))?;
    if !status.success() {
        return Err(Failure::Failed(format!("set installed hostname: {status}")));
    }
    let actual = read_hostname(Path::new("/proc/sys/kernel/hostname"), 0)?;
    if actual.as_ref() != Some(name) {
        return Err(Failure::Failed(
            "kernel hostname differs from the saved choice".into(),
        ));
    }
    Ok(())
}

/// A server's cloud metadata (td-svc/DESIGN.md §10, "Cloud metadata"),
/// once the network is up: the service the firmware's DMI names gives the
/// hostname, saved and then set, which td-netd's daemon renders into
/// `/etc/hosts`, and Ed25519 keys for the file a NoCloud seed would have
/// written. An attached seed, a machine no cloud's DMI names, or a forge on
/// GCE changes nothing. On Azure the VM then reports ready, whatever its metadata
/// gave, since it booted and has its image's way in; a failure of both is
/// reported whole.
fn apply_cloud_metadata(admission: &allocation::Alloc) -> Result<(), Failure> {
    let cloud = match cloud::source(
        Path::new(metadata::NOCLOUD_MARKER),
        Path::new(cloud::DMI),
        Path::new("/"),
        login_state::Owner::ROOT,
    )
    .map_err(Failure::Failed)?
    {
        cloud::Source::Cloud(cloud) => cloud,
        cloud::Source::Nowhere(reason) => return emit(reason).map_err(Failure::Failed),
    };
    let deadline = std::time::Instant::now() + cloud::BUDGET;
    let applied = cloud::fetch(admission, cloud, cloud::IMDS, deadline)
        .map_err(|error| Failure::Failed(format!("{} metadata: {error}", cloud.name())))
        .and_then(|request| apply_cloud_request(cloud, &request));
    if cloud == cloud::Cloud::Azure {
        match cloud::report_ready(cloud::WIRESERVER, deadline) {
            Ok(incarnation) => emit(&format!(
                "TD-CLOUD-METADATA-READY azure incarnation={incarnation}\n"
            ))
            .map_err(Failure::Failed)?,
            Err(error) => {
                let report = format!("azure ready report: {error}");
                return Err(Failure::Failed(match applied {
                    Err(Failure::Failed(fetch) | Failure::Usage(fetch)) => {
                        format!("{fetch}; {report}")
                    }
                    Ok(()) => report,
                }));
            }
        }
    }
    applied
}

fn apply_cloud_request(cloud: cloud::Cloud, request: &metadata::Request) -> Result<(), Failure> {
    for reason in &request.skipped {
        emit(&format!("TD-CLOUD-METADATA-SKIPPED {reason}\n")).map_err(Failure::Failed)?;
    }
    if !request.keys.is_empty() {
        saved::write_synced(
            Path::new(ssh_policy::SSHD_METADATA_AUTHORIZED_KEYS),
            &metadata::keys_file(&request.keys),
            0o644,
            Some((0, 0)),
        )
        .map_err(Failure::Failed)?;
    }
    if let Some(name) = &request.hostname {
        let state = Path::new(DEFAULT_STATE_DIR);
        let boundary = check_persistent(state)?;
        make_dir(state, 0o755)?;
        sync_directories(state, Some(&boundary))?;
        saved::write_hostname(&state.join(HOSTNAME), name).map_err(Failure::Failed)?;
        // Last: td-netd's daemon renders /etc/hosts when the kernel's name
        // changes.
        set_kernel_hostname(name)?;
    }
    emit(&format!(
        "TD-CLOUD-METADATA-APPLIED {} hostname={} keys={}\n",
        cloud.name(),
        request
            .hostname
            .as_ref()
            .map_or("-", hostname::Hostname::name),
        request.keys.len()
    ))
    .map_err(Failure::Failed)
}

/// A server's instance metadata (td-svc/DESIGN.md §10, "Instance
/// metadata"): an attached NoCloud seed's hostname becomes the saved name
/// the `hostname` unit then applies, and its Ed25519 keys the root-owned
/// file the server's sshd policy names. No seed changes nothing; a seed
/// that does not parse changes nothing and fails the unit.
fn apply_metadata() -> Result<(), Failure> {
    let Some(metadata::Seed { device, meta, user }) =
        metadata::read_nocloud().map_err(Failure::Failed)?
    else {
        return emit("TD-METADATA-NONE\n").map_err(Failure::Failed);
    };
    // Before the seed's files are parsed, so one whose content is refused
    // still stands the cloud sources aside; a scan that fails does not.
    saved::write_synced(
        Path::new(metadata::NOCLOUD_MARKER),
        format!("{device}\n").as_bytes(),
        0o644,
        Some((0, 0)),
    )
    .map_err(Failure::Failed)?;
    let request = metadata::seed_request(&meta, &user)
        .map_err(|error| Failure::Failed(format!("NoCloud seed {device}: {error}")))?;
    for reason in &request.skipped {
        emit(&format!("TD-METADATA-SKIPPED {reason}\n")).map_err(Failure::Failed)?;
    }
    // Keys first: /run is always writable, so a name that cannot be saved
    // does not withhold them.
    if !request.keys.is_empty() {
        let keys = metadata::keys_file(&request.keys);
        saved::write_synced(
            Path::new(ssh_policy::SSHD_METADATA_AUTHORIZED_KEYS),
            &keys,
            0o644,
            Some((0, 0)),
        )
        .map_err(Failure::Failed)?;
        // A devbox keeps them for its boots with no seed
        // (td-forge/DEVBOXES.md, "Provisioning").
        if devbox::keep(&keys).map_err(Failure::Failed)? {
            emit_args(format_args!(
                "{DEVBOX_KEPT_MARKER} keys={}\n",
                request.keys.len()
            ))
            .map_err(Failure::Failed)?;
        }
    }
    if let Some(name) = &request.hostname {
        let state = Path::new(DEFAULT_STATE_DIR);
        let boundary = check_persistent(state)?;
        make_dir(state, 0o755)?;
        sync_directories(state, Some(&boundary))?;
        saved::write_hostname(&state.join(HOSTNAME), name).map_err(Failure::Failed)?;
    }
    emit(&format!(
        "TD-METADATA-APPLIED nocloud {device} hostname={} keys={}\n",
        request
            .hostname
            .as_ref()
            .map_or("-", hostname::Hostname::name),
        request.keys.len()
    ))
    .map_err(Failure::Failed)
}

fn provision_machine_id(path: &Path) -> Result<Outcome, Failure> {
    match read_optional(path)? {
        Some(text) => {
            let metadata = std::fs::metadata(path)
                .map_err(|e| Failure::Failed(format!("stat {}: {e}", path.display())))?;
            enforce_mode(path, &metadata, 0o444)?;
            machineid::validate(&text).map_err(|why| {
                Failure::Failed(format!(
                    "{}: {why}. Refusing to replace it - this machine's id is not \
                     something to discard over a bad read; move the file aside \
                     deliberately if it is unrecoverable",
                    path.display()
                ))
            })?;
            Ok(Outcome::Present)
        }
        None => {
            let mut bytes = [0u8; 16];
            read_entropy(&mut bytes)?;
            // 0444: everything on the machine may read its id, nothing should
            // rewrite it in place.
            write_durably(path, machineid::encode(&bytes).as_bytes(), 0o444)?;
            Ok(Outcome::Created)
        }
    }
}

/// Delegate Ed25519 generation and fingerprinting to `ssh-keygen`. A complete existing
/// pair is preserved. A power cut in the first boot leaves a private key without its
/// public half, or an empty file: the public half is written from the private key, and
/// a pair without a private key's bytes, which was never an identity, is generated.
/// A lone public key means the identity is lost, and that is a hard error.
fn provision_host_key(config: &Config, plan: &Plan) -> Result<(Outcome, String), Failure> {
    let private_written = is_written(&plan.host_key)?;
    let public_written = is_written(&plan.host_key_pub)?;
    let outcome = match (private_written, public_written) {
        (true, true) => Outcome::Present,
        (true, false) => {
            let derived = derive_public_key(config, plan)?;
            write_durably(&plan.host_key_pub, derived.as_bytes(), 0o644)?;
            Outcome::Present
        }
        (false, false) => {
            // `ssh-keygen` refuses a name that is taken, so an empty file that
            // cannot be removed is reported there.
            for path in [&plan.host_key, &plan.host_key_pub] {
                let _ = std::fs::remove_file(path);
            }
            let output = std::process::Command::new(&config.keygen)
                .arg("-q")
                .arg("-t")
                .arg("ed25519")
                .arg("-N")
                .arg("")
                .arg("-C")
                .arg("td-ssh-host-key")
                .arg("-f")
                .arg(&plan.host_key)
                .output()
                .map_err(|e| {
                    Failure::Failed(format!(
                        "run `{}` to generate {}: {e} - this machine has no SSH host \
                         identity, so sshd will refuse to start",
                        config.keygen,
                        plan.host_key.display()
                    ))
                })?;
            require_keygen_success(config, "generate Ed25519 host key", &output)?;
            Outcome::Created
        }
        (false, true) => {
            return Err(Failure::Failed(format!(
                "incomplete SSH host identity: private key {} is missing or empty, public key \
                 {} is present. Refusing to replace either file; restore the private key or \
                 move both aside deliberately",
                plan.host_key.display(),
                plan.host_key_pub.display(),
            )))
        }
    };
    // Trust nothing: the daemon that reads this key next has no way to report a
    // missing file except by refusing to start, so check here where the
    // diagnostic can still say which path is wrong.
    for (path, mode) in [(&plan.host_key, 0o600), (&plan.host_key_pub, 0o644)] {
        let metadata = std::fs::metadata(path).map_err(|e| {
            Failure::Failed(format!(
                "`{}` reported success but {} is not there: {e}",
                config.keygen,
                path.display()
            ))
        })?;
        enforce_mode(path, &metadata, mode)?;
        std::fs::File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|e| Failure::Failed(format!("fsync {}: {e}", path.display())))?;
    }
    std::fs::File::open(&plan.key_dir)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| Failure::Failed(format!("fsync {}: {e}", plan.key_dir.display())))?;

    // The public file is only a cache of what the private identity says. Parse the
    // private key and derive its public half before trusting either one: otherwise a
    // valid but mismatched .pub file would make us report a fingerprint the daemon
    // does not present, while a malformed private key would still look "stable".
    let derived = derive_public_key(config, plan)?;
    let public = std::fs::read_to_string(&plan.host_key_pub)
        .map_err(|e| Failure::Failed(format!("read {}: {e}", plan.host_key_pub.display())))?;
    let derived_identity = derived_identity(&derived, plan)?;
    let recorded_identity = ed25519_public_identity(
        &public,
        &format!("recorded public key {}", plan.host_key_pub.display()),
    )?;
    if derived_identity != recorded_identity {
        return Err(Failure::Failed(format!(
            "SSH host key pair does not match: {} derives a different public key than {}. \
             Refusing to report or replace either identity",
            plan.host_key.display(),
            plan.host_key_pub.display()
        )));
    }

    let output = std::process::Command::new(&config.keygen)
        .arg("-l")
        .arg("-E")
        .arg("sha256")
        .arg("-f")
        .arg(&plan.host_key_pub)
        .output()
        .map_err(|e| {
            Failure::Failed(format!(
                "run `{}` to fingerprint {}: {e}",
                config.keygen,
                plan.host_key_pub.display()
            ))
        })?;
    require_keygen_success(config, "fingerprint Ed25519 host key", &output)?;
    let reply = String::from_utf8_lossy(&output.stdout);
    let mut words = reply.split_whitespace();
    let bits = words.next();
    let fingerprint = words.next();
    let algorithm = words.next_back();
    let valid = bits == Some("256")
        && fingerprint.is_some_and(|value| {
            value
                .strip_prefix("SHA256:")
                .is_some_and(|digest| !digest.is_empty())
        })
        && algorithm == Some("(ED25519)")
        && reply.lines().count() == 1;
    if !valid {
        return Err(Failure::Failed(format!(
            "`{} -l -E sha256` printed {reply:?}, expected one 256-bit Ed25519 SHA-256 \
             fingerprint line",
            config.keygen
        )));
    }
    let Some(fingerprint) = fingerprint else {
        return Err(Failure::Failed(format!(
            "`{} -l -E sha256` omitted the fingerprint",
            config.keygen
        )));
    };
    Ok((outcome, fingerprint.to_string()))
}

/// The public key line of the private host key, which `ssh-keygen` parses first.
fn derive_public_key(config: &Config, plan: &Plan) -> Result<String, Failure> {
    let output = std::process::Command::new(&config.keygen)
        .arg("-y")
        .arg("-P")
        .arg("")
        .arg("-f")
        .arg(&plan.host_key)
        .output()
        .map_err(|e| {
            Failure::Failed(format!(
                "run `{}` to derive the public key from {}: {e}",
                config.keygen,
                plan.host_key.display()
            ))
        })?;
    require_keygen_success(config, "derive Ed25519 public host key", &output)?;
    let derived = String::from_utf8(output.stdout).map_err(|e| {
        Failure::Failed(format!(
            "`{} -y` printed a non-UTF-8 public key for {}: {e}",
            config.keygen,
            plan.host_key.display()
        ))
    })?;
    derived_identity(&derived, plan)?;
    Ok(derived)
}

fn derived_identity(derived: &str, plan: &Plan) -> Result<(String, String), Failure> {
    ed25519_public_identity(
        derived,
        &format!("public key derived from {}", plan.host_key.display()),
    )
}

fn ed25519_public_identity(text: &str, source: &str) -> Result<(String, String), Failure> {
    let mut words = text.split_whitespace();
    let algorithm = words.next();
    let encoded = words.next();
    if algorithm != Some("ssh-ed25519")
        || encoded.is_none_or(str::is_empty)
        || text.lines().count() != 1
    {
        return Err(Failure::Failed(format!(
            "{source} is not one Ed25519 public-key line"
        )));
    }
    let Some(encoded) = encoded else {
        return Err(Failure::Failed(format!(
            "{source} omits its public-key encoding"
        )));
    };
    Ok(("ssh-ed25519".to_string(), encoded.to_string()))
}

fn path_exists(path: &Path) -> Result<bool, Failure> {
    Ok(inspect(path)?.is_some())
}

/// Whether `path` is there with something in it: a cut between creating a
/// file and syncing it leaves it empty.
fn is_written(path: &Path) -> Result<bool, Failure> {
    Ok(inspect(path)?.is_some_and(|metadata| !metadata.is_file() || metadata.len() > 0))
}

fn inspect(path: &Path) -> Result<Option<std::fs::Metadata>, Failure> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::Failed(format!(
            "inspect {} before provisioning: {error}",
            path.display()
        ))),
    }
}

fn require_keygen_success(
    config: &Config,
    operation: &str,
    output: &std::process::Output,
) -> Result<(), Failure> {
    if output.status.success() {
        return Ok(());
    }
    Err(Failure::Failed(format!(
        "`{}` failed to {operation} ({}): {}",
        config.keygen,
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    )))
}

/// Create the file the daemon authorizes from, EMPTY. A fresh machine must
/// authorize nobody, and the daemon treats a missing file as deny-all too — but a
/// file that exists is one an operator can append to without first knowing where
/// it goes or what it may contain.
fn provision_authorized_keys(path: &Path) -> Result<Outcome, Failure> {
    match read_optional(path)? {
        Some(text) => {
            let keys = text
                .lines()
                .filter(|line| {
                    let line = line.trim();
                    !line.is_empty() && !line.starts_with('#')
                })
                .count();
            // Repair the mode every boot, not just at create. It admits no
            // account on a td image, but an older deployment read it as
            // root's: if anything ever widened it, a local user could append a
            // key that a rollback would honour, and it would survive reboots.
            let metadata = std::fs::metadata(path)
                .map_err(|e| Failure::Failed(format!("stat {}: {e}", path.display())))?;
            enforce_mode(path, &metadata, 0o600)?;
            emit_err(&authorized_keys_report(path, keys));
            Ok(Outcome::Present)
        }
        None => {
            write_durably(path, AUTHORIZED_KEYS_HEADER.as_bytes(), 0o600)?;
            Ok(Outcome::Created)
        }
    }
}

/// The console line for the persistent authorization file. Keys there admit no
/// one on this deployment, but a rollback to one that does not lock root
/// restores root SSH with them
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch,
/// "The rollback window"), so a file that holds any says so. Nothing on this deployment can remove
/// them.
fn authorized_keys_report(path: &Path, keys: usize) -> String {
    let mut line = format!("td-firstboot: {} holds {keys} key(s)\n", path.display());
    if keys > 0 {
        line.push_str(&format!(
            "td-firstboot: warning: no account logs in with {}; a deployment built before \
             root was locked admits root with its keys, and only physical access can remove them\n",
            path.display()
        ));
    }
    line
}

/// Read a file that is expected to be absent on a first boot. Any error OTHER
/// than "not there" is propagated: a state file we cannot read is not a state file
/// that does not exist, and treating the two alike is how identity gets replaced.
fn read_optional(path: &Path) -> Result<Option<String>, Failure> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Failure::Failed(format!("read {}: {e}", path.display()))),
    }
}

/// 16 bytes from the kernel CSPRNG, read as an ordinary file so this crate needs
/// no RNG dependency.
///
/// `/dev/random`, NOT `/dev/urandom`: this runs as the fifth sysinit job, before
/// networking, and urandom will hand out bytes from a CRNG that is not yet seeded.
/// A fleet of identical VMs first-booting the same image would then mint correlated
/// identities — precisely what per-machine identity exists to prevent. Since Linux
/// 5.6 `/dev/random` blocks only until the CRNG is initialized and is otherwise
/// identical, which is the tradeoff worth taking for a key that lives as long as
/// the machine.
fn read_entropy(bytes: &mut [u8; 16]) -> Result<(), Failure> {
    std::fs::File::open("/dev/random")
        .and_then(|mut random| random.read_exact(bytes))
        .map_err(|e| Failure::Failed(format!("read {} bytes from /dev/random: {e}", bytes.len())))
}

fn make_dir(path: &Path, mode: u32) -> Result<(), Failure> {
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
    {
        Ok(()) => {}
        Err(e) => {
            return Err(Failure::Failed(format!(
                "create {} (mode {mode:o}): {e}",
                path.display()
            )))
        }
    }
    // `recursive(true)` is silent when the directory already exists, so the mode
    // above only applies the first time. Repair it, so a directory an earlier
    // version created too permissively is fixed rather than trusted.
    let metadata = std::fs::metadata(path)
        .map_err(|e| Failure::Failed(format!("stat {}: {e}", path.display())))?;
    enforce_mode(path, &metadata, mode)
}

/// Reset a path's permission bits when they are not what this program requires.
/// Only on mismatch: the common case is a boot that changes nothing on persistent
/// storage.
fn enforce_mode(path: &Path, metadata: &std::fs::Metadata, mode: u32) -> Result<(), Failure> {
    if metadata.permissions().mode() & 0o7777 == mode {
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| Failure::Failed(format!("chmod {} to {mode:o}: {e}", path.display())))
}

/// Write through a same-directory temporary and rename. The rename is atomic, so
/// no reader — and no interrupted first boot — can observe a half-written identity
/// file; and because a malformed one is a hard error rather than a regeneration,
/// "half-written" would otherwise be a machine that refuses to provision. `mode`
/// is applied at CREATE time so a 0600 file is never briefly world-readable, and
/// both the file and its directory are fsync'd: the boot that generated an
/// identity must not continue as if it had one that is still only in page cache.
fn write_durably(path: &Path, bytes: &[u8], mode: u32) -> Result<(), Failure> {
    write_durably_owned(path, bytes, mode, None)
}

/// `write_durably`, with the file handed to `owner` before the rename
/// publishes it. Ownership and mode are set through the open descriptor, so
/// no reader ever sees the file under the writer's identity, nothing a
/// pathname could be swapped for is ever chowned, and an interrupted run
/// leaves no root-owned file for a later run to leave alone.
fn write_durably_owned(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    owner: Option<&ApplicationHome>,
) -> Result<(), Failure> {
    saved::write_synced(path, bytes, mode, owner.map(|owner| (owner.uid, owner.gid)))
        .map_err(Failure::Failed)
}

/// Markers to stdout. A closed reader is a clean exit, not a panic: `println!`
/// panics on a failed write and Rust leaves SIGPIPE ignored, so `td-firstboot |
/// head` would abort — which the no-panic rule forbids.
fn emit(text: &str) -> Result<(), String> {
    emit_args(format_args!("{text}"))
}

/// `emit` of what `args` formats, written as it is formatted: nothing is
/// allocated before the write.
fn emit_args(args: std::fmt::Arguments<'_>) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    match out.write_fmt(args).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Diagnostics to stderr — at sysinit this IS the console log. A failure to report
/// a failure has nowhere left to go, so drop it rather than panic.
fn emit_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes()).and_then(|()| err.flush());
}

#[cfg(test)]
static TEST_ADMISSION: allocation::Alloc = allocation::Alloc::UNLIMITED;

#[cfg(test)]
fn parse(args: &[String]) -> Result<Invocation, Failure> {
    parse_in(&TEST_ADMISSION, args)
}

#[cfg(test)]
mod hostname_tests {
    use super::*;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "td-hostname-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            path
        }
        fn owner(&self) -> u32 {
            std::fs::metadata(&self.0).unwrap().uid()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_choice_survives_a_new_deployment_default_and_repeated_boots() {
        let scratch = Scratch::new();
        let default = scratch.file("default", b"td\n");
        let state = scratch.0.join("hostname");
        assert_eq!(
            provision_hostname(&state, &default, scratch.owner())
                .unwrap()
                .name(),
            "td"
        );
        scratch.file("hostname", b"my-laptop\n");
        let before = std::fs::metadata(&state).unwrap();
        scratch.file("default", b"new-release-default\n");
        for _ in 0..2 {
            assert_eq!(
                provision_hostname(&state, &default, scratch.owner())
                    .unwrap()
                    .name(),
                "my-laptop"
            );
            let after = std::fs::metadata(&state).unwrap();
            assert_eq!(
                (after.ino(), after.mtime(), after.mtime_nsec()),
                (before.ino(), before.mtime(), before.mtime_nsec())
            );
        }
        assert_eq!(std::fs::read(&state).unwrap(), b"my-laptop\n");
        assert_eq!(before.mode() & 0o7777, 0o644);
    }

    #[test]
    fn malformed_state_is_never_replaced_by_the_default() {
        let scratch = Scratch::new();
        let default = scratch.file("default", b"td\n");
        for bytes in [
            b"".as_slice(),
            b"UPPER\n",
            b"td\n\n",
            b"td\0\n",
            &[0xff],
            &[b'a'; 65],
        ] {
            let state = scratch.file("hostname", bytes);
            assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
            assert_eq!(std::fs::read(&state).unwrap(), bytes);
        }
        let state = scratch.file("hostname", b"my-td\n");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
        assert_eq!(std::fs::metadata(&state).unwrap().mode() & 0o7777, 0o666);
        std::fs::remove_file(&state).unwrap();
        std::os::unix::fs::symlink("absent", &state).unwrap();
        assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
        std::fs::remove_file(&state).unwrap();
        std::fs::create_dir(&state).unwrap();
        assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
    }

    #[test]
    fn invalid_or_unreadable_defaults_do_not_create_state() {
        let scratch = Scratch::new();
        let state = scratch.0.join("hostname");
        let default = scratch.0.join("default");
        assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
        scratch.file("default", b"invalid default\n");
        assert!(provision_hostname(&state, &default, scratch.owner()).is_err());
        assert!(!state.exists());
        scratch.file("default", b"td\n");
        assert!(provision_hostname(&state, &default, scratch.owner().wrapping_add(1)).is_err());
        assert!(!state.exists());
        assert!(matches!(
            parse(&["hostname".into()]),
            Ok(Invocation::Hostname)
        ));
        assert!(parse(&["hostname".into(), "unexpected".into()]).is_err());
        assert!(matches!(
            parse(&["metadata".into()]),
            Ok(Invocation::Metadata)
        ));
        assert!(parse(&["metadata".into(), "unexpected".into()]).is_err());
        assert!(matches!(
            parse(&["devbox-keys".into()]),
            Ok(Invocation::DevboxKeys)
        ));
        assert!(parse(&["devbox-keys".into(), "unexpected".into()]).is_err());
        assert!(matches!(
            parse(&["devbox-kvm".into()]),
            Ok(Invocation::DevboxKvm)
        ));
        assert!(parse(&["devbox-kvm".into(), "1000".into()]).is_err());
        assert!(matches!(
            parse(&["cloud-metadata".into()]),
            Ok(Invocation::CloudMetadata)
        ));
        assert!(parse(&["cloud-metadata".into(), "unexpected".into()]).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `parse` without the `Invocation` wrapper, for the argv shapes that must
    /// yield a provisioning config.
    fn config(args: &[&str]) -> Result<Config, Failure> {
        match parse(&args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>())? {
            Invocation::Provision(config) => Ok(config),
            Invocation::Help
            | Invocation::Hostname
            | Invocation::Metadata
            | Invocation::DevboxKeys
            | Invocation::DevboxKvm
            | Invocation::CloudMetadata
            | Invocation::CheckPrincipals(..)
            | Invocation::CheckPrimaryName(_, _)
            | Invocation::PreparePrimaryProfile(_)
            | Invocation::EnsureLoginDirectory(_)
            | Invocation::CheckLoginDirectory(_)
            | Invocation::RenderPrimarySshd(..)
            | Invocation::ConsoleLoginState
            | Invocation::StagePrimaryName(_, _, _)
            | Invocation::CheckLaunchApplication(..)
            | Invocation::AllocateApplication(..)
            | Invocation::AllocateWorkload(..)
            | Invocation::PrepareWorkload(..)
            | Invocation::GrantTable(..)
            | Invocation::CheckLaunchSession(..) => Err(Failure::Usage(
                "asked for a non-provisioning operation".to_string(),
            )),
        }
    }

    #[test]
    fn application_launch_checks_require_a_canonical_owner_and_one_name() {
        let arguments = ["check-launch-application", "1000", "mail"].map(String::from);
        assert!(
            matches!(parse(&arguments), Ok(Invocation::CheckLaunchApplication(1000, name)) if name == "mail")
        );
        let arguments = ["allocate-application", "1000", "firefox"].map(String::from);
        assert!(
            matches!(parse(&arguments), Ok(Invocation::AllocateApplication(1000, name)) if name == "firefox")
        );
        for verb in ["check-launch-application", "allocate-application"] {
            for arguments in [
                vec![verb],
                vec![verb, "01000", "mail"],
                vec![verb, "0", "mail"],
                vec![verb, "1000", "../mail"],
                vec![verb, "1000", "Mail"],
                vec![verb, "1000", "mail", "extra"],
            ] {
                assert!(
                    parse(&arguments.into_iter().map(String::from).collect::<Vec<_>>()).is_err()
                );
            }
        }
    }

    #[test]
    fn workload_and_grant_operands_spend_the_invocation_allowance() {
        for (words, copies) in [
            (&["prepare-workload", "1000", "workspace", "agent-1"][..], 1),
            (&["allocate-workload", "1000", "sandbox", "build"][..], 1),
            (&["allocate-application", "1000", "photo"][..], 1),
            (&["check-launch-application", "1000", "photo"][..], 1),
            (
                &[
                    "grant-table",
                    "1000",
                    "revoke",
                    "sandbox",
                    "build",
                    "Documents",
                ][..],
                2,
            ),
            (&["grant-table", "1000", "list", "sandbox", "build"][..], 1),
            (
                &["grant-table", "1000", "network", "sandbox", "build", "off"][..],
                1,
            ),
            (&["grant-table", "1000", "clear", "sandbox", "build"][..], 1),
            (
                &[
                    "grant-table",
                    "1000",
                    "grant",
                    "sandbox",
                    "build",
                    "ro",
                    "Documents",
                ][..],
                2,
            ),
        ] {
            let args: Vec<_> = words.iter().map(|s| String::from(*s)).collect();
            {
                for n in 0..copies {
                    assert!(
                        matches!(parse_in(&allocation::Alloc::new(n), &args), Err(Failure::Failed(s)) if s.is_empty())
                    );
                }
                assert!(parse_in(&allocation::Alloc::new(copies), &args).is_ok());
                assert!(
                    matches!(collect_args(&allocation::Alloc::new(0), args.iter().cloned()), Err(Failure::Failed(s)) if s.is_empty())
                );
                let prepared = (1..=args.len())
                    .find_map(|attempts| {
                        let root = allocation::Alloc::new(attempts);
                        collect_args(&root, args.iter().cloned())
                            .ok()
                            .map(|input| (root, input))
                    })
                    .unwrap();
                assert!(
                    matches!(parse_in(&prepared.0, &prepared.1), Err(Failure::Failed(s)) if s.is_empty())
                );
            }
        }
    }

    #[test]
    fn account_components_fit_the_longest_named_delegation() {
        let mut storage = [0; 32];
        assert_eq!(
            account_component(&mut storage, u32::MAX).unwrap(),
            "4294967295"
        );
        assert_eq!(
            account_component(&mut storage, workload_accounts::delegation(131071).unwrap())
                .unwrap(),
            "td-workload-131071"
        );
        assert!(account_component(&mut storage, "a".repeat(33)).is_err());
    }

    /// A workload allocation names a canonical owner, a known kind and a
    /// name in the ledger's grammar, and nothing else; which kinds are
    /// allocated is the store's rule.
    #[test]
    fn workload_allocations_take_an_owner_a_kind_and_a_name() {
        use workload_accounts::Kind;
        let parsed = |arguments: &[&str]| {
            let mut all = vec!["allocate-workload".to_string()];
            all.extend(arguments.iter().map(|a| (*a).to_string()));
            parse(&all)
        };
        assert!(matches!(
            parsed(&["1000", "sandbox", "default"]),
            Ok(Invocation::AllocateWorkload(1000, Kind::Sandbox, name)) if name == "default"
        ));
        assert!(matches!(
            parsed(&["1000", "workspace", "agent"]),
            Ok(Invocation::AllocateWorkload(1000, Kind::Workspace, _))
        ));
        for arguments in [
            &[][..],
            &["1000", "sandbox"],
            &["1000", "sandbox", "default", "extra"],
            &["01000", "sandbox", "default"],
            &["0", "sandbox", "default"],
            &["65534", "sandbox", "default"],
            &["1000", "Sandbox", "default"],
            &["1000", "service", "default"],
            &["1000", "sandbox", "Default"],
            &["1000", "sandbox", "../default"],
            &["1000", "sandbox", ""],
        ] {
            assert!(parsed(arguments).is_err(), "{arguments:?}");
        }
        // A launch's preparation takes the same words and is its own verb.
        let prepare = |arguments: &[&str]| {
            let mut all = vec!["prepare-workload".to_string()];
            all.extend(arguments.iter().map(|a| (*a).to_string()));
            parse(&all)
        };
        assert!(matches!(
            prepare(&["1000", "sandbox", "default"]),
            Ok(Invocation::PrepareWorkload(1000, Kind::Sandbox, name)) if name == "default"
        ));
        for arguments in [
            &["1000", "sandbox"][..],
            &["01000", "sandbox", "default"],
            &["1000", "Sandbox", "default"],
            &["1000", "sandbox", "../default"],
        ] {
            assert!(prepare(arguments).is_err(), "{arguments:?}");
        }
    }

    /// td-authd's grant requests: a canonical owner, a known kind, a name
    /// in the ledger's grammar and exactly the verb's operands; the path's
    /// own rules are the table's.
    #[test]
    fn grant_requests_take_one_verb_and_exactly_its_operands() {
        use principal_store::GrantVerb;
        use workload_accounts::Kind;
        use workload_grants::Access;
        let parsed = |arguments: &[&str]| {
            let mut all = vec!["grant-table".to_string()];
            all.extend(arguments.iter().map(|a| (*a).to_string()));
            parse(&all)
        };
        for (arguments, kind, expected) in [
            (
                &["1000", "list", "application", "firefox"][..],
                Kind::Application,
                GrantVerb::List,
            ),
            (
                &[
                    "1000",
                    "grant",
                    "application",
                    "firefox",
                    "ro",
                    "My Pictures",
                ],
                Kind::Application,
                GrantVerb::Grant(Access::ReadOnly, "My Pictures".into()),
            ),
            (
                &["1000", "grant", "sandbox", "default", "rw", "src"],
                Kind::Sandbox,
                GrantVerb::Grant(Access::ReadWrite, "src".into()),
            ),
            (
                &["1000", "revoke", "application", "firefox", "Downloads"],
                Kind::Application,
                GrantVerb::Revoke("Downloads".into()),
            ),
            (
                &["1000", "network", "sandbox", "default", "host"],
                Kind::Sandbox,
                GrantVerb::Network(workload_grants::Network::Host),
            ),
            (
                &["1000", "network", "sandbox", "default", "off"],
                Kind::Sandbox,
                GrantVerb::Network(workload_grants::Network::Off),
            ),
            (
                &["1000", "clear", "sandbox", "default"],
                Kind::Sandbox,
                GrantVerb::Clear,
            ),
        ] {
            match parsed(arguments) {
                Ok(Invocation::GrantTable(1000, parsed_kind, name, verb)) => {
                    assert_eq!(parsed_kind, kind);
                    assert_eq!(name, arguments[3]);
                    assert_eq!(verb, expected);
                }
                _ => panic!("{arguments:?}"),
            }
        }
        for arguments in [
            &[][..],
            &["1000", "list", "application"],
            &["01000", "list", "application", "firefox"],
            &["999", "list", "application", "firefox"],
            &["1000", "list", "service", "firefox"],
            &["1000", "list", "application", "Firefox"],
            &["1000", "list", "application", "firefox", "extra"],
            &["1000", "grant", "application", "firefox", "Downloads"],
            &["1000", "grant", "application", "firefox", "rx", "Downloads"],
            &["1000", "grant", "application", "firefox", "ro", "a", "b"],
            &["1000", "revoke", "application", "firefox"],
            &[
                "1000",
                "revoke",
                "application",
                "firefox",
                "rw",
                "Downloads",
            ],
            &["1000", "add", "application", "firefox", "Downloads"],
            &["1000", "network", "sandbox", "default"],
            &["1000", "network", "sandbox", "default", "on"],
            &["1000", "network", "sandbox", "default", "host", "x"],
            &["1000", "clear", "sandbox"],
            &["1000", "clear", "sandbox", "default", "x"],
        ] {
            assert!(
                matches!(parsed(arguments), Err(Failure::Usage(_))),
                "{arguments:?}"
            );
        }
    }

    /// Exactly the lines td-authd reads: a listing's count and rows, or one
    /// marker for what a change did.
    #[test]
    fn grant_replies_are_one_marker_or_a_counted_listing() {
        use principal_store::{GrantReply, NetworkChange};
        use workload_grants::Network;
        use workload_grants::{Access, Change, Directory};
        let rows = || {
            vec![
                Directory {
                    access: Access::ReadOnly,
                    path: "My Pictures".into(),
                },
                Directory {
                    access: Access::ReadWrite,
                    path: "Downloads".into(),
                },
            ]
        };
        assert_eq!(
            GrantReply::List {
                directories: rows(),
                network: None
            }
            .to_string(),
            "TD-GRANTS\t2\nro\tMy Pictures\nrw\tDownloads\n"
        );
        assert_eq!(
            GrantReply::List {
                directories: Vec::new(),
                network: None
            }
            .to_string(),
            "TD-GRANTS\t0\n"
        );
        // A sandbox's listing carries its network after the count.
        assert_eq!(
            GrantReply::List {
                directories: rows(),
                network: Some(Network::Host)
            }
            .to_string(),
            "TD-GRANTS\t2\thost\nro\tMy Pictures\nrw\tDownloads\n"
        );
        assert_eq!(
            GrantReply::List {
                directories: Vec::new(),
                network: Some(Network::Off)
            }
            .to_string(),
            "TD-GRANTS\t0\toff\n"
        );
        for (reply, line) in [
            (GrantReply::Granted(Change::Added), "TD-GRANT-ADDED\n"),
            (GrantReply::Granted(Change::Changed), "TD-GRANT-CHANGED\n"),
            (
                GrantReply::Granted(Change::Unchanged),
                "TD-GRANT-UNCHANGED\n",
            ),
            (GrantReply::Revoked, "TD-GRANT-REVOKED\n"),
            (
                GrantReply::Networked(NetworkChange::Changed),
                "TD-GRANT-CHANGED\n",
            ),
            (
                GrantReply::Networked(NetworkChange::Unchanged),
                "TD-GRANT-UNCHANGED\n",
            ),
            (GrantReply::Cleared(3), "TD-GRANT-CLEARED\t3\n"),
            (GrantReply::Cleared(0), "TD-GRANT-CLEARED\t0\n"),
        ] {
            assert_eq!(reply.to_string(), line);
        }
        let mut storage = [0; 32];
        let mut sink = std::io::Cursor::new(storage.as_mut_slice());
        write!(sink, "{}", GrantReply::Cleared(3)).unwrap();
        let written = sink.position() as usize;
        assert_eq!(&storage[..written], b"TD-GRANT-CLEARED\t3\n");
        let listing = GrantReply::List {
            directories: rows(),
            network: Some(Network::Host),
        };
        let expected = b"TD-GRANTS\t2\thost\nro\tMy Pictures\nrw\tDownloads\n";
        let mut storage = [0; 64];
        let mut sink = std::io::Cursor::new(storage.as_mut_slice());
        write!(sink, "{listing}").unwrap();
        let written = sink.position() as usize;
        assert_eq!(&storage[..written], expected);
        let mut partial = [0; 24];
        assert!(write!(partial.as_mut_slice(), "{listing}").is_err());
        assert_eq!(partial.as_slice(), &expected[..partial.len()]);
    }

    #[test]
    fn launch_session_checks_take_only_the_complete_typed_tuple() {
        let args = ["check-launch-session", "tester", "1000", "993"].map(String::from);
        assert!(
            matches!(parse(&args), Ok(Invocation::CheckLaunchSession(user, 1000, 993)) if user == "tester")
        );
        for name in ["123".to_string(), "a".repeat(32)] {
            let mut valid = args.clone();
            valid[1] = name;
            assert!(parse(&valid).is_ok());
        }
        let mut too_long = args.clone();
        too_long[1] = "a".repeat(33);
        assert!(parse(&too_long).is_err());
        for count in 1..4 {
            assert!(parse(&args[..count]).is_err());
        }
        let mut extra = args.to_vec();
        extra.push("--enroll-principals".into());
        assert!(parse(&extra).is_err());
        for (field, values) in [
            (1, ["../root", "x:y", "-tester"]),
            (2, ["0", "01000", "65534"]),
            (3, ["0", "0993", "1000"]),
        ] {
            for value in values {
                let mut invalid = args.clone();
                invalid[field] = value.into();
                assert!(parse(&invalid).is_err());
            }
        }
    }

    #[test]
    fn the_default_run_provisions_the_image_paths_and_checks_the_mount() {
        for argv in [vec![], vec!["provision"]] {
            let config = config(&argv).unwrap();
            assert_eq!(config.state, PathBuf::from("/var/lib/td"));
            assert_eq!(config.keygen, "/bin/ssh-keygen");
            assert!(config.require_persistent);

            let plan = Plan::of(&config);
            assert_eq!(plan.key_dir, PathBuf::from("/var/lib/td/ssh"));
            assert_eq!(plan.machine_id, PathBuf::from("/var/lib/td/machine-id"));
            assert_eq!(
                plan.host_key,
                PathBuf::from("/var/lib/td/ssh/ssh_host_ed25519_key")
            );
            assert_eq!(
                plan.host_key_pub,
                PathBuf::from("/var/lib/td/ssh/ssh_host_ed25519_key.pub")
            );
            assert_eq!(
                plan.authorized_keys,
                PathBuf::from("/var/lib/td/ssh/authorized_keys")
            );
        }
    }

    /// An operator-named state dir has no implied mount, so the persistence check
    /// does not apply to it — and that relaxation must not leak into the default.
    #[test]
    fn an_explicit_state_dir_relocates_everything_and_drops_the_mount_check() {
        let config = config(&["--state-dir", "/srv/state", "--keygen", "/opt/ssh-keygen"]).unwrap();
        assert!(!config.require_persistent);
        assert_eq!(config.keygen, "/opt/ssh-keygen");
        let plan = Plan::of(&config);
        assert_eq!(plan.key_dir, PathBuf::from("/srv/state/ssh"));
        assert_eq!(plan.machine_id, PathBuf::from("/srv/state/machine-id"));
    }

    #[test]
    fn a_bad_argv_is_a_usage_error_not_a_partial_provision() {
        for argv in [
            vec!["--state-dir"],
            vec!["--keygen"],
            vec!["--nonesuch"],
            vec!["provision", "extra"],
            vec!["provision", "provision"],
        ] {
            assert!(
                matches!(config(&argv), Err(Failure::Usage(_))),
                "`td-firstboot {argv:?}` must be rejected as a usage error"
            );
        }
    }

    #[test]
    fn help_is_not_a_provisioning_run() {
        for argv in [vec!["-h"], vec!["--help"], vec!["provision", "--help"]] {
            let argv: Vec<String> = argv.iter().map(|a| (*a).to_string()).collect();
            assert!(matches!(parse(&argv), Ok(Invocation::Help)));
        }
    }

    #[test]
    fn primary_application_selection_loads_the_account_and_preserves_explicit_configuration() {
        let selected =
            config(&["provision", "--application-primary", "--enroll-principals"]).unwrap();
        assert_eq!(selected.applications, ApplicationSelection::Primary);
        assert!(selected.require_persistent);
        assert!(selected.enroll_principals);
        for home in ["/home/alice", "/var/home/alice"] {
            let mut loads = 0;
            let resolved = selected
                .applications
                .resolve(|| {
                    loads += 1;
                    principals::primary_account::parse(&format!(
                        "alice:x:1000:1000:Alice:{home}:/bin/sh\n"
                    ))
                })
                .unwrap();
            assert_eq!(loads, 1);
            assert_eq!(
                resolved,
                Some(ApplicationHome {
                    home: PathBuf::from("/home/alice"),
                    uid: 1000,
                    gid: 1000,
                })
            );
        }
        let explicit = config(&[
            "--application-home",
            "/srv/human",
            "--application-owner",
            "1001:1002",
        ])
        .unwrap();
        let mut loads = 0;
        for selection in [&explicit.applications, &ApplicationSelection::None] {
            let resolved = selection
                .resolve(|| {
                    loads += 1;
                    Err(std::io::Error::other(
                        "explicit configuration must not load passwd",
                    ))
                })
                .unwrap();
            match selection {
                ApplicationSelection::Explicit(home) => assert_eq!(resolved.as_ref(), Some(home)),
                ApplicationSelection::None => assert_eq!(resolved, None),
                ApplicationSelection::Primary => panic!("fixture is explicit"),
            }
        }
        assert_eq!(loads, 0);
    }

    #[test]
    fn primary_application_flags_preserve_existing_provisioning_constraints() {
        for args in [
            vec!["--application-primary", "--application-primary"],
            vec!["--application-primary", "--application-home", "/home/alice"],
            vec!["--application-owner", "1000:1000", "--application-primary"],
            vec![
                "--application-primary",
                "--application-home",
                "/home/alice",
                "--application-owner",
                "1000:1000",
            ],
            vec!["--application-primary", "alice"],
            vec![
                "--application-primary",
                "--enroll-principals",
                "--state-dir",
                "/tmp/state",
            ],
        ] {
            assert!(matches!(config(&args), Err(Failure::Usage(_))), "{args:?}");
        }
    }

    #[test]
    fn invalid_primary_account_refuses_before_any_provisioning_write() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "td-firstboot-primary-refusal-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let state = root.join("state");
        let args = [
            "provision",
            "--application-primary",
            "--state-dir",
            state.to_str().unwrap(),
            "--keygen",
            "/must-not-run-keygen",
        ]
        .map(String::from);
        for passwd in [
            "root:x:0:0:Root:/root:/bin/sh\n",
            "alice:x:1000:1000:Alice:/home/alice:/bin/sh\nalias:x:1000:1000:Alias:/home/alias:/bin/sh\n",
            "alice:x:1000:1001:Alice:/home/alice:/bin/sh\n",
        ] {
            let expected = principals::primary_account::parse(passwd).unwrap_err().to_string();
            let result = run_with_primary(&TEST_ADMISSION, &args, || principals::primary_account::parse(passwd));
            assert!(matches!(result, Err(Failure::Failed(error)) if error == expected));
            assert!(!state.exists(), "invalid primary created state");
        }
        let result = run_with_primary(&TEST_ADMISSION, &args, || {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(matches!(result, Err(Failure::Failed(_))));
        assert!(!state.exists());
    }

    #[test]
    fn the_application_flags_come_as_a_pair() {
        let paired = config(&[
            "provision",
            "--application-home",
            "/home/tester",
            "--application-owner",
            "1000:1000",
        ])
        .unwrap();
        assert_eq!(
            paired.applications,
            ApplicationSelection::Explicit(ApplicationHome {
                home: PathBuf::from("/home/tester"),
                uid: 1000,
                gid: 1000,
            })
        );
        assert!(
            paired.require_persistent,
            "the pair does not relax the mount check"
        );
        assert_eq!(
            config(&[]).unwrap().applications,
            ApplicationSelection::None
        );
        for argv in [
            vec!["--application-home", "/home/tester"],
            vec!["--application-owner", "1000:1000"],
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "1000",
            ],
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "a:b",
            ],
            // The leave-unchanged sentinel, and a home whose last name a
            // trailing slash, `.` or `..` would resolve through a link.
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "4294967295:1000",
            ],
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "1000:4294967295",
            ],
            vec![
                "--application-home",
                "/home/tester/",
                "--application-owner",
                "1000:1000",
            ],
            vec![
                "--application-home",
                "/home/tester/.",
                "--application-owner",
                "1000:1000",
            ],
            vec![
                "--application-home",
                "/home/tester/..",
                "--application-owner",
                "1000:1000",
            ],
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "0:0",
            ],
            vec![
                "--application-home",
                "/home/tester",
                "--application-owner",
                "1000:0",
            ],
            vec![
                "--application-home",
                "home/tester",
                "--application-owner",
                "1000:1000",
            ],
            vec!["--application-home"],
        ] {
            assert!(
                matches!(config(&argv), Err(Failure::Usage(_))),
                "`td-firstboot {argv:?}` must be a usage error"
            );
        }
    }

    #[test]
    fn application_configurations_are_provisioned_once_in_the_human_home() {
        let root_guard = td_fs::TempDir::new("td-firstboot-applications").unwrap();
        let root = root_guard.path().to_path_buf();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let metadata = std::fs::metadata(&home).unwrap();
        let owner = ApplicationHome {
            home: home.clone(),
            uid: metadata.uid(),
            gid: metadata.gid(),
        };

        let retired = home.join(".td/app/mail/config/td-mail");
        std::fs::create_dir_all(&retired).unwrap();
        std::fs::write(retired.join("config.toml"), "retired configuration").unwrap();
        std::fs::write(retired.join("password"), "retired password").unwrap();
        let first = provision_applications(&owner).unwrap();
        assert_eq!(
            first,
            vec![("mail", Outcome::Created), ("news", Outcome::Created)]
        );
        let mail = home.join(".config/td-mail/config.toml");
        let password = home.join(".config/td-mail/password");
        let news = home.join(".config/td-news/config.toml");
        for path in [&mail, &news] {
            let metadata = std::fs::metadata(path).unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o7777,
                0o600,
                "{}",
                path.display()
            );
            assert_eq!((metadata.uid(), metadata.gid()), (owner.uid, owner.gid));
        }
        for directory in [".config", ".config/td-mail", ".config/td-news"] {
            let metadata = std::fs::metadata(home.join(directory)).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.permissions().mode() & 0o7777, 0o700, "{directory}");
            assert_eq!((metadata.uid(), metadata.gid()), (owner.uid, owner.gid));
        }
        assert_eq!(
            std::fs::read_to_string(retired.join("config.toml")).unwrap(),
            "retired configuration"
        );
        assert_eq!(
            std::fs::read_to_string(retired.join("password")).unwrap(),
            "retired password"
        );
        assert_eq!(std::fs::read_to_string(&mail).unwrap(), MAIL_CONFIG);
        assert!(!password.exists());
        assert_eq!(std::fs::read_to_string(&news).unwrap(), NEWS_CONFIG);

        // The operator's edit survives every later boot; a missing sibling
        // is created without touching it.
        std::fs::write(&mail, "edited\n").unwrap();

        let second = provision_applications(&owner).unwrap();
        assert_eq!(
            second,
            vec![("mail", Outcome::Present), ("news", Outcome::Present)]
        );
        assert_eq!(std::fs::read_to_string(&mail).unwrap(), "edited\n");
        assert!(!password.exists());
        let third = provision_applications(&owner).unwrap();
        assert_eq!(
            third,
            vec![("mail", Outcome::Present), ("news", Outcome::Present)]
        );

        // Existing configuration is left untouched regardless of its file mode.
        std::fs::set_permissions(&mail, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&news).unwrap();
        assert_eq!(
            provision_applications(&owner).unwrap(),
            vec![("mail", Outcome::Present), ("news", Outcome::Created)]
        );
        assert_eq!(std::fs::read_to_string(&news).unwrap(), NEWS_CONFIG);
        assert_eq!(std::fs::read_to_string(&mail).unwrap(), "edited\n");

        // Somebody else's home, or none, is skipped and said, not failed.
        let foreign = ApplicationHome {
            uid: owner.uid.wrapping_add(1),
            ..owner.clone()
        };
        assert_eq!(provision_applications(&foreign).unwrap(), Vec::new());
        let absent = ApplicationHome {
            home: root.join("nobody"),
            ..owner.clone()
        };
        assert_eq!(provision_applications(&absent).unwrap(), Vec::new());
        // A symlink where a state directory should be is refused outright.
        let linked_home = root.join("linked");
        std::fs::create_dir_all(&linked_home).unwrap();
        std::os::unix::fs::symlink(&root, linked_home.join(".config")).unwrap();
        let linked = ApplicationHome {
            home: linked_home,
            ..owner.clone()
        };
        assert!(provision_applications(&linked).is_err());
        // So is a file, or anything else that is not a directory.
        let filed_home = root.join("filed");
        std::fs::create_dir_all(&filed_home).unwrap();
        std::fs::write(filed_home.join(".config"), "").unwrap();
        let filed = ApplicationHome {
            home: filed_home,
            ..owner.clone()
        };
        assert!(provision_applications(&filed).is_err());
        // A home that is itself a link, or a file, is skipped like an absent
        // one: the jail resolves a home through its own rules, not this one.
        std::os::unix::fs::symlink(&home, root.join("home-link")).unwrap();
        std::fs::write(root.join("home-file"), "").unwrap();
        for odd in ["home-link", "home-file"] {
            let odd = ApplicationHome {
                home: root.join(odd),
                ..owner.clone()
            };
            assert_eq!(provision_applications(&odd).unwrap(), Vec::new());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_authorized_keys_header_authorizes_nobody() {
        for line in AUTHORIZED_KEYS_HEADER.lines() {
            assert!(
                line.starts_with('#'),
                "a shipped authorized_keys line that is not a comment would grant access: {line:?}"
            );
        }
    }

    /// A held key admits no one now but would admit root after a rollback to a
    /// deployment from before root was locked, so the console says so; an
    /// empty file is one plain line.
    #[test]
    fn a_held_authorized_key_warns_of_the_rollback_window() {
        let path = Path::new("/var/lib/td/ssh/authorized_keys");
        assert_eq!(
            authorized_keys_report(path, 0),
            "td-firstboot: /var/lib/td/ssh/authorized_keys holds 0 key(s)\n"
        );
        let held = authorized_keys_report(path, 2);
        assert!(held.starts_with("td-firstboot: /var/lib/td/ssh/authorized_keys holds 2 key(s)\n"));
        assert!(held.contains("warning: no account logs in with"), "{held}");
        assert!(held.contains("admits root with its keys"), "{held}");
        assert!(
            held.contains("only physical access can remove them"),
            "{held}"
        );
        assert_eq!(held.lines().count(), 2);
    }

    /// What a power cut in the first boot leaves is completed: a private key
    /// alone keeps its identity, and one that never got its bytes is made
    /// again. A public key alone, or a private one that does not parse, is
    /// refused and left as it is.
    #[test]
    fn an_interrupted_first_boot_is_completed_and_a_lost_identity_refused() {
        // The shell writes the script, so no descriptor open for writing it
        // can reach a child of another test and make its start fail.
        const KEYGEN: &str = r#"#!/bin/sh
for path; do :; done
case "$1" in
-q) for file in "$path" "$path.pub"; do [ ! -e "$file" ] || exit 1; done
    echo NEW > "$path"; echo 'ssh-ed25519 NEW' > "$path.pub" ;;
-y) read -r key < "$path"
    case "$key" in OLD|NEW) echo "ssh-ed25519 $key" ;; *) exit 1 ;; esac ;;
-l) echo '256 SHA256:stub td-ssh-host-key (ED25519)' ;;
esac
"#;
        let scratch = td_fs::TempDir::new("td-firstboot-host-key").unwrap();
        let keygen = scratch.join("keygen");
        assert!(std::process::Command::new("/bin/sh")
            .args(["-c", "printf %s \"$1\" > \"$2\" && chmod 755 \"$2\"", "sh"])
            .arg(KEYGEN)
            .arg(&keygen)
            .status()
            .unwrap()
            .success());
        let refused: [Option<&str>; 2] = [None, None];
        for (case, before, after) in [
            (
                "new",
                [None, None],
                [Some("NEW\n"), Some("ssh-ed25519 NEW\n")],
            ),
            (
                "public missing",
                [Some("OLD\n"), None],
                [Some("OLD\n"), Some("ssh-ed25519 OLD\n")],
            ),
            (
                "public empty",
                [Some("OLD\n"), Some("")],
                [Some("OLD\n"), Some("ssh-ed25519 OLD\n")],
            ),
            (
                "private empty",
                [Some(""), None],
                [Some("NEW\n"), Some("ssh-ed25519 NEW\n")],
            ),
            (
                "private missing",
                [None, Some("ssh-ed25519 OLD\n")],
                refused,
            ),
            (
                "private lost its bytes",
                [Some(""), Some("ssh-ed25519 OLD\n")],
                refused,
            ),
            ("private malformed", [Some("BAD\n"), None], refused),
        ] {
            let state = scratch.join(case);
            let config = config(&[
                "--state-dir",
                state.to_str().unwrap(),
                "--keygen",
                keygen.to_str().unwrap(),
            ])
            .unwrap();
            let plan = Plan::of(&config);
            std::fs::create_dir_all(&plan.key_dir).unwrap();
            let files = [&plan.host_key, &plan.host_key_pub];
            for (path, text) in files.iter().zip(before) {
                if let Some(text) = text {
                    std::fs::write(path, text).unwrap();
                }
            }
            let read = || files.map(|path| std::fs::read_to_string(path).ok());
            let held = before.map(|text| text.map(str::to_string));
            match provision_host_key(&config, &plan) {
                Ok((outcome, _)) => {
                    assert_eq!(read(), after.map(|text| text.map(str::to_string)), "{case}");
                    let made = after[0] == Some("NEW\n");
                    assert_eq!(outcome == Outcome::Created, made, "{case}");
                    let modes = files
                        .map(|path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777);
                    assert_eq!(modes, [0o600, 0o644], "{case}");
                }
                Err(_) => {
                    assert_eq!(after, refused, "{case}");
                    assert_eq!(read(), held, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_public_identity_is_one_ed25519_line_with_an_encoded_key() {
        assert_eq!(
            ed25519_public_identity("ssh-ed25519 AAAA comment with spaces\n", "fixture").unwrap(),
            ("ssh-ed25519".to_string(), "AAAA".to_string())
        );
        for invalid in [
            "",
            "ssh-ed25519",
            "ssh-rsa AAAA",
            "ssh-ed25519 AAAA\nssh-ed25519 BBBB\n",
        ] {
            assert!(
                ed25519_public_identity(invalid, "fixture").is_err(),
                "accepted {invalid:?}"
            );
        }
    }

    /// The markers are a contract with the boot oracle: distinct, and neither one
    /// a prefix of the other (the oracle latches on substrings).
    #[test]
    fn the_markers_are_distinct_and_not_substrings_of_each_other() {
        assert_ne!(NEW_MARKER, STABLE_MARKER);
        assert!(!NEW_MARKER.contains(STABLE_MARKER));
        assert!(!STABLE_MARKER.contains(NEW_MARKER));
        assert!(!NEW_MARKER.contains(HOST_KEY_PREFIX));
        assert!(!STABLE_MARKER.contains(HOST_KEY_PREFIX));
        assert!(HOST_KEY_PREFIX.ends_with(' '), "the fingerprint follows it");
    }
}

#[cfg(test)]
mod ssh_forms {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use ssh_render::ssh_form;

    /// The policy for the admitted `primary` account, in the form the login
    /// state under the same `root` selects.
    fn sshd_policy(primary: &str, root: &Path, owner: login_state::Owner) -> String {
        ssh_policy::config(
            primary,
            ssh_render::selected(root, owner),
            ssh_policy::Provisioned::No,
        )
    }

    /// The policy's fixed lines for `alice`, written out independently of the
    /// formatter, in td-ssh/DESIGN.md §5's keywords alone.
    const BEFORE: &str = "Port 22\n\
        ListenAddress 0.0.0.0\n\
        HostKey /etc/ssh/ssh_host_ed25519_key\n\
        AuthorizedKeysFile /etc/ssh/authorized_keys\n\
        PermitRootLogin no\n\
        LoginGraceTime 30\n\
        MaxAuthTries 3\n\
        MaxSessions 4\n\
        Match User alice\n\
        \tAuthorizedKeysFile /run/td-ssh-selftest-authorized_keys\n";

    const NAMES: &[&str] = &[
        "alice",
        "tester",
        "a",
        "z0_-",
        "abcdefghijklmnopqrstuvwxyz012345",
    ];

    const ROOT_REFUSED: &str = "PermitRootLogin no\n";

    fn ordinary(name: &str) -> String {
        BEFORE
            .replace(ROOT_REFUSED, &format!("{ROOT_REFUSED}AllowUsers {name} td-admin\n"))
            .replace("Match User alice\n", &format!("Match User td-admin\n\tAuthorizedKeysFile /var/lib/td-admin/authorized_keys\n\tForceCommand /bin/td-admin ssh\n\tPermitTTY no\n\tMaxSessions 1\nMatch User {name}\n"))
            .replace(
                "/run/td-ssh-selftest-authorized_keys\n",
                "/run/td-ssh-selftest-authorized_keys .ssh/authorized_keys\n",
            )
    }

    #[test]
    fn desktop_primary_keys_and_admin_restrictions_are_independent_of_enrollment() {
        for name in NAMES {
            let ordinary = ssh_policy::config(
                name,
                ssh_policy::Form::Ordinary,
                ssh_policy::Provisioned::No,
            );
            assert!(ordinary.ends_with(&format!(
                "Match User {name}\n\tAuthorizedKeysFile /run/td-ssh-selftest-authorized_keys .ssh/authorized_keys\n"
            )));
            let enforced = ssh_policy::config(
                name,
                ssh_policy::Form::Enforced,
                ssh_policy::Provisioned::No,
            );
            assert_eq!(enforced, ordinary);
        }
    }

    /// A server's policy adds its provisioned and instance-metadata keys to
    /// the primary's block in both forms and changes nothing else; the
    /// desktop never names them.
    #[test]
    fn only_a_server_policy_names_the_provisioned_keys() {
        use ssh_policy::{Form, Provisioned};
        for name in NAMES {
            for form in [Form::Ordinary, Form::Enforced] {
                let desktop = ssh_policy::config(name, form, ssh_policy::Provisioned::No);
                assert!(!desktop.contains(ssh_policy::SSHD_PROVISIONED_AUTHORIZED_KEYS));
                assert!(!desktop.contains(ssh_policy::SSHD_METADATA_AUTHORIZED_KEYS));
                let server = ssh_policy::config(name, form, Provisioned::Server);
                let admin = server.split_once("Match User td-admin\n").unwrap().1;
                let admin = admin.split_once("Match User ").unwrap().0;
                assert_eq!(admin, "\tAuthorizedKeysFile /var/lib/td-admin/authorized_keys\n\tForceCommand /bin/td-admin ssh\n\tPermitTTY no\n\tMaxSessions 1\n");
                assert_eq!(
                    server.contains(".ssh/authorized_keys"),
                    form == Form::Ordinary
                );
                assert_eq!(server.matches("/var/lib/td/authorized-keys").count(), 1);
                assert_eq!(
                    server.matches("/run/td-metadata-authorized-keys").count(),
                    1
                );
                let block = server.split_once(&format!("Match User {name}\n"));
                assert!(block.is_some_and(|(_, block)| block.contains("authorized-keys")));
            }
        }
    }

    /// A root holding a valid `var/lib/td/login`, owned by the test's IDs.
    struct Root {
        _scratch: td_fs::TempDir,
        root: PathBuf,
        owner: login_state::Owner,
    }

    impl Root {
        fn new() -> Self {
            let scratch = td_fs::TempDir::new("td-firstboot-ssh-form").unwrap();
            let root = scratch.path().to_path_buf();
            std::fs::DirBuilder::new()
                .mode(0o755)
                .recursive(true)
                .create(root.join("var/lib/td"))
                .unwrap();
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(login_state::directory(&root))
                .unwrap();
            let meta = std::fs::metadata(&root).unwrap();
            Self {
                _scratch: scratch,
                root,
                owner: login_state::Owner {
                    uid: meta.uid(),
                    gid: meta.gid(),
                },
            }
        }

        fn login(&self) -> PathBuf {
            login_state::directory(&self.root)
        }

        fn policy(&self, name: &str) -> String {
            sshd_policy(name, &self.root, self.owner)
        }
    }

    /// Ordinary boot admits the primary's remote keys but never root.
    #[test]
    fn the_ordinary_form_refuses_root_and_consults_primary_remote_keys() {
        let ordinary_alice = ordinary("alice");
        assert_eq!(ordinary_alice.matches(ROOT_REFUSED).count(), 1);
        assert!(!ordinary_alice.contains("prohibit-password"));
        assert!(ordinary_alice.contains("AllowUsers alice td-admin\n"));
        for name in NAMES {
            assert_eq!(
                ssh_policy::config(
                    name,
                    ssh_policy::Form::Ordinary,
                    ssh_policy::Provisioned::No
                ),
                ordinary(name)
            );
        }
        let root = Root::new();
        for name in NAMES {
            assert_eq!(root.policy(name), ordinary(name));
        }
        // Temporaries, other names and another account's record are not the record.
        for entry in ["tmp-0123", "cutover-reboot", "1001", "100", "10000"] {
            std::fs::write(root.login().join(entry), b"").unwrap();
        }
        assert_eq!(root.policy("alice"), ordinary("alice"));
    }

    /// The exact enforced bytes TOKEN-LOGIN.md pins: `AllowUsers PRIMARY`
    /// follows `PermitRootLogin no`, still in the global section before the
    /// primary's `Match` block; nothing else moves.
    #[test]
    fn the_enforced_form_refuses_root_and_admits_primary_and_restricted_admin() {
        for name in NAMES {
            let policy = ssh_policy::config(
                name,
                ssh_policy::Form::Enforced,
                ssh_policy::Provisioned::No,
            );
            assert_eq!(policy, ordinary(name));
            let lines: Vec<&str> = policy.lines().collect();
            let rule = |prefix: &str| {
                let found: Vec<usize> = lines
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| line.starts_with(prefix))
                    .map(|(at, _)| at)
                    .collect();
                assert_eq!(found.len(), 1, "{prefix} in {policy}");
                found[0]
            };
            let root_rule = rule("PermitRootLogin ");
            let allow = rule("AllowUsers ");
            let matched = rule(&format!("Match User {name}"));
            assert_eq!(lines[root_rule], "PermitRootLogin no");
            assert_eq!(lines[allow], format!("AllowUsers {name} td-admin"));
            assert_eq!(lines[matched], format!("Match User {name}"));
            assert_eq!(allow, root_rule + 1);
            assert!(allow < matched, "AllowUsers must be global");
            assert!(!policy.contains("prohibit-password"));
            assert!(!policy.contains("DenyUsers") && !policy.contains("AllowGroups"));
        }
        assert_eq!(
            ssh_policy::config(
                "alice",
                ssh_policy::Form::Enforced,
                ssh_policy::Provisioned::No
            ),
            ordinary("alice")
        );
    }

    #[test]
    fn only_unenrolled_selects_the_ordinary_form() {
        use login_state::{Cause, State};
        assert_eq!(ssh_form(State::Unenrolled), ssh_policy::Form::Ordinary);
        for state in [
            State::Enrolled,
            State::Protected,
            State::Unavailable(Cause::DirectoryDamaged),
            State::Unavailable(Cause::RecordDamaged),
            State::Unavailable(Cause::Unreadable),
        ] {
            assert_eq!(ssh_form(state), ssh_policy::Form::Enforced, "{state:?}");
        }
    }

    /// The record's name in any shape is enrolled; its bytes are never read.
    #[test]
    fn enrolling_a_desktop_preserves_its_ssh_policy() {
        let root = Root::new();
        let record = root.login().join("1000");
        std::fs::write(&record, b"not a record").unwrap();
        assert_eq!(root.policy("alice"), ordinary("alice"));
        std::fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink("missing", &record).unwrap();
        assert_eq!(root.policy("alice"), ordinary("alice"));
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert_eq!(root.policy("tester"), ordinary("tester"));
        std::fs::remove_dir(&record).unwrap();
        assert_eq!(root.policy("alice"), ordinary("alice"));
    }

    /// Each way the directory is damaged, including one that only the
    /// production owner sees, keeps desktop SSH reachable.
    #[test]
    fn a_damaged_login_directory_preserves_desktop_ssh() {
        let root = Root::new();
        let login = root.login();
        let damaged = Some(login_state::State::Unavailable(
            login_state::Cause::DirectoryDamaged,
        ));
        let check = |root: &Root| {
            assert_eq!(
                Some(login_state::state_as(&root.root, root.owner, 1000)),
                damaged
            );
            assert_eq!(root.policy("alice"), ordinary("alice"));
        };
        for mode in [0o750, 0o755, 0o701, 0o500, 0o1700] {
            std::fs::set_permissions(&login, std::fs::Permissions::from_mode(mode)).unwrap();
            check(&root);
        }
        std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o700)).unwrap();
        let held = root.root.join("held");
        std::fs::rename(&login, &held).unwrap();
        check(&root);
        std::fs::write(&login, b"").unwrap();
        check(&root);
        std::fs::remove_file(&login).unwrap();
        std::os::unix::fs::symlink(&held, &login).unwrap();
        check(&root);
        std::fs::remove_file(&login).unwrap();
        std::fs::rename(&held, &login).unwrap();
        assert_eq!(root.policy("alice"), ordinary("alice"));
        let td = root.root.join("var/lib/td");
        let real = root.root.join("var/lib/real");
        std::fs::rename(&td, &real).unwrap();
        std::os::unix::fs::symlink("real", &td).unwrap();
        check(&root);
        std::fs::remove_file(&td).unwrap();
        std::fs::rename(&real, &td).unwrap();
        let foreign = login_state::Owner {
            uid: root.owner.uid ^ 1,
            ..root.owner
        };
        assert_eq!(sshd_policy("alice", &root.root, foreign), ordinary("alice"));
        // Production reads root's directory; the test's is root's only as root.
        if root.owner != login_state::Owner::ROOT {
            assert_eq!(
                sshd_policy("alice", &root.root, login_state::Owner::ROOT),
                ordinary("alice")
            );
        }
        for odd in [Path::new("relative"), &root.root.join("var/..")] {
            assert_eq!(sshd_policy("alice", odd, root.owner), ordinary("alice"));
        }
        assert_eq!(
            sshd_policy("alice", &root.root.join("absent"), root.owner),
            ordinary("alice")
        );
        assert_eq!(root.policy("alice"), ordinary("alice"));
    }

    /// A read that fails other than by damage is the predicate's error:
    /// unavailable, never unenrolled, so the enforced form.
    #[test]
    fn a_state_that_cannot_be_read_renders_the_enforced_form() {
        let root = Root::new();
        let td = root.root.join("var/lib/td");
        std::fs::set_permissions(&td, std::fs::Permissions::from_mode(0o000)).unwrap();
        let state = login_state::state_as(&root.root, root.owner, 1000);
        // Only root overrides the search permission.
        if root.owner.uid != 0 {
            assert_eq!(
                state,
                login_state::State::Unavailable(login_state::Cause::Unreadable)
            );
            assert_eq!(root.policy("alice"), ordinary("alice"));
        }
        std::fs::set_permissions(&td, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(root.policy("alice"), ordinary("alice"));
    }

    /// The name both forms admit is the one the shared account validation
    /// admits, which carries none of `ssh_config`'s pattern characters, so
    /// `AllowUsers` and `Match User` name exactly that account.
    #[test]
    fn the_admitted_primary_is_the_validated_account() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\n\
                      bob:x:1001:1001::/home/bob:/bin/sh\n\
                      alice:x:1000:1000::/home/alice:/bin/sh\n";
        let primary = principals::primary_account::parse(passwd).unwrap();
        assert_eq!(primary.name(), "alice");
        let root = Root::new();
        std::fs::write(root.login().join("1000"), b"").unwrap();
        let policy = root.policy(primary.name());
        assert!(policy.contains("\nAllowUsers alice td-admin\n"));
        assert!(policy.contains("\nMatch User alice\n"));
        for name in NAMES {
            assert!(principals::primary_account::validate_name(name).is_ok());
        }
        for name in [
            "*", "a*", "a?", "!a", "a,b", "a@b", "a b", "a\tb", "A", "1a", "", "a.b",
        ] {
            assert!(
                principals::primary_account::validate_name(name).is_err(),
                "{name:?}"
            );
        }
    }
}

#[cfg(test)]
mod principal_arguments {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    #[test]
    fn server_policy_requires_only_the_verified_root() {
        let args = ["render-primary-sshd", "/sysroot"].map(str::to_owned);
        assert!(
            matches!(parse(&args), Ok(Invocation::RenderPrimarySshd(root, ssh_policy::Provisioned::No))
            if root == Path::new("/sysroot"))
        );
        let args = ["render-primary-sshd", "--provisioned-keys", "/sysroot"].map(str::to_owned);
        assert!(
            matches!(parse(&args), Ok(Invocation::RenderPrimarySshd(root, ssh_policy::Provisioned::Server))
            if root == Path::new("/sysroot"))
        );
        let args = ["render-primary-sshd", "--mail", "/sysroot"].map(str::to_owned);
        assert!(
            matches!(parse(&args), Ok(Invocation::RenderPrimarySshd(root, ssh_policy::Provisioned::Mail))
            if root == Path::new("/sysroot"))
        );
        let args = ["render-primary-sshd", "--forge", "/sysroot"].map(str::to_owned);
        assert!(
            matches!(parse(&args), Ok(Invocation::RenderPrimarySshd(root, ssh_policy::Provisioned::Forge))
            if root == Path::new("/sysroot"))
        );
        for args in [
            vec!["render-primary-sshd"],
            vec!["render-primary-sshd", "--forge"],
            vec!["render-primary-sshd", "--mail"],
            vec!["render-primary-sshd", "--provisioned-keys"],
            vec!["render-primary-sshd", "/sysroot", "root"],
            vec!["render-primary-sshd", "/sysroot", "--provisioned-keys"],
            vec!["render-primary-sshd", "--provisioned-key", "/sysroot"],
            vec!["render-primary-sshd", "--provisioned-keys", "/sysroot", "x"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            assert!(matches!(parse(&args), Err(Failure::Usage(_))));
        }
        let args = ["render-primary-sshd", "/td-missing-primary-sshd-root"].map(str::to_owned);
        assert!(matches!(
            run(&TEST_ADMISSION, &args),
            Err(Failure::Failed(_))
        ));
    }

    /// The in-boot render is one fixed word: no root, no other operand.
    #[test]
    fn the_running_render_takes_no_operand() {
        assert!(matches!(
            parse(&["console-login-state".to_owned()]),
            Ok(Invocation::ConsoleLoginState)
        ));
        for extra in ["/", "/sysroot", "--state-dir"] {
            let args = ["console-login-state", extra].map(str::to_owned);
            assert!(matches!(parse(&args), Err(Failure::Usage(_))));
        }
    }

    #[test]
    fn the_login_directory_verbs_take_exactly_one_root() {
        for verb in ["ensure-login-directory", "check-login-directory"] {
            let args = [verb, "/sysroot"].map(str::to_owned);
            assert!(matches!(
                (verb, parse(&args)),
                ("ensure-login-directory", Ok(Invocation::EnsureLoginDirectory(root)))
                    | ("check-login-directory", Ok(Invocation::CheckLoginDirectory(root)))
                    if root == Path::new("/sysroot")
            ));
            for args in [vec![verb], vec![verb, "/sysroot", "/sysroot"]] {
                let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
                assert!(matches!(parse(&args), Err(Failure::Usage(_))));
            }
        }
    }

    /// A refusal is one console line, `td-firstboot: login directory
    /// refused: ` and its reason, and a nonzero exit; it repairs nothing.
    #[test]
    fn a_refused_login_directory_is_one_line_and_a_failure() {
        let root =
            std::env::temp_dir().join(format!("td-firstboot-login-refusal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("var")).unwrap();
        let args = [
            "ensure-login-directory".to_owned(),
            root.display().to_string(),
        ];
        let Err(Failure::Failed(message)) = run(&TEST_ADMISSION, &args) else {
            panic!("a root without var/lib must be refused");
        };
        let lib = root.join("var/lib");
        assert_eq!(
            message,
            format!("login directory refused: {lib:?} is missing")
        );
        assert!(!message.contains('\n'));
        assert!(!lib.exists());
        let args = [
            "check-login-directory".to_owned(),
            root.display().to_string(),
        ];
        let Err(Failure::Failed(message)) = run(&TEST_ADMISSION, &args) else {
            panic!("a missing directory must be invalid");
        };
        assert!(
            message.starts_with("login directory invalid: "),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn primary_profile_preparation_requires_only_the_staged_root() {
        let args: Vec<String> = ["prepare-primary-profile", "/sysroot"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(
            matches!(parse(&args), Ok(Invocation::PreparePrimaryProfile(root)) if root == Path::new("/sysroot"))
        );
        for args in [
            vec!["prepare-primary-profile"],
            vec!["prepare-primary-profile", "/sysroot", "alice"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            assert!(matches!(parse(&args), Err(Failure::Usage(_))));
        }
    }

    #[test]
    fn primary_name_staging_requires_one_new_output_root() {
        let args: Vec<String> = ["stage-primary-name", "/staged", "alice", "/prepared"]
            .map(str::to_owned)
            .into();
        assert!(
            matches!(parse(&args), Ok(Invocation::StagePrimaryName(root, name, output))
            if root == Path::new("/staged") && name == "alice" && output == Path::new("/prepared"))
        );
        for length in 1..args.len() {
            assert!(parse(&args[..length]).is_err());
        }
        let mut extra = args;
        extra.push("--enroll-principals".into());
        assert!(parse(&extra).is_err());
    }

    #[test]
    fn primary_name_check_takes_exactly_a_root_and_name() {
        let args: Vec<String> = ["check-primary-name", "/staged", "alice"]
            .map(str::to_owned)
            .into();
        assert!(
            matches!(parse(&args), Ok(Invocation::CheckPrimaryName(root, name))
            if root == Path::new("/staged") && name == "alice")
        );
        assert!(parse(&args[..1]).is_err());
        assert!(parse(&args[..2]).is_err());
        let mut extra = args;
        extra.push("--state-dir".into());
        assert!(parse(&extra).is_err());
    }

    /// A desktop root must carry its declarations and a server's must not:
    /// neither check passes vacuously on the other profile's tree.
    #[test]
    fn the_staged_declarations_follow_the_profile() {
        use std::os::unix::fs::PermissionsExt;
        let guard = td_fs::TempDir::new("td-firstboot-declarations").unwrap();
        let etc = guard.path().join("etc");
        std::fs::create_dir(&etc).unwrap();
        std::fs::set_permissions(guard.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(deployment_declarations(guard.path(), false)
            .unwrap()
            .is_none());
        assert!(deployment_declarations(guard.path(), true).is_err());
        let file = etc.join("td-bus-applications.tsv");
        std::fs::write(&file, "td-bus-applications-v2\t1000\nmail\tservice\t\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let declared = deployment_declarations(guard.path(), true)
            .unwrap()
            .unwrap();
        assert_eq!(declared.rows().len(), 1);
        assert!(deployment_declarations(guard.path(), false).is_err());
    }

    #[test]
    fn staged_check_accepts_only_a_deployment_root() {
        let args = ["check-principals".to_string(), "/staged".to_string()];
        assert!(
            matches!(parse(&args), Ok(Invocation::CheckPrincipals(root, false)) if root == Path::new("/staged"))
        );
        assert!(parse(&args[..1]).is_err());
        let mut desktop = args.to_vec();
        desktop.push("--applications".into());
        assert!(matches!(
            parse(&desktop),
            Ok(Invocation::CheckPrincipals(_, true))
        ));
        let mut mixed = args.to_vec();
        mixed.push("--enroll-principals".into());
        assert!(parse(&mixed).is_err());
        desktop.push("--applications".into());
        assert!(parse(&desktop).is_err());
    }

    #[test]
    fn enrollment_is_explicit_and_cannot_redirect_persistent_state() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>()
        };
        let Invocation::Provision(config) =
            parse(&args(&["provision", "--enroll-principals"])).unwrap()
        else {
            panic!("expected provision");
        };
        assert!(config.enroll_principals && config.require_persistent);
        for arguments in [
            vec!["--enroll-principals", "--enroll-principals"],
            vec!["--enroll-principals", "--state-dir", "/tmp/private"],
            vec!["--state-dir", "/tmp/private", "--enroll-principals"],
            vec!["--enroll-principals=yes"],
        ] {
            assert!(matches!(parse(&args(&arguments)), Err(Failure::Usage(_))));
        }
    }
}
