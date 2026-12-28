//! `server-image`: a server deployment on a disk image that UEFI firmware
//! boots unchanged (td-svc/DESIGN.md, "Profiles"; "Cloud images" there says
//! which clouds' disks and NICs its kernel drives and what each cloud needs).
//! The deployment is built from the recipe graph, or with `--from-release`
//! taken from a signed release (`server_release`).
//!
//! The image is the installed layout of td-install/DESIGN.md §4: a GPT
//! whose ESP holds the deployment's EFI-stub kernel and a selector bound to
//! this run's key and the volume, and a Btrfs volume carrying the signed
//! deployment and a `@var` provisioned with the primary account's name and
//! SSH keys. The key is made for this run and discarded: a server image is
//! immutable, and a newer image replaces it. `--vhd` appends a fixed-VHD
//! footer, the disk format Azure takes and AWS imports.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use td_engine::allocation::Alloc;

use super::build_iso::{live_medium, publish, refuse_stale, staged_path, Admitted, LiveMedium};
pub(crate) use super::server_release::Publisher;
use super::server_release::{Source, ENDPOINT};
use super::{
    build_btrfs_tools, build_system_stem, create_persistent_volume_layout, create_scratch_dir,
    media, provision_selector, RunVolume, Scratch, TestProbes, VerifiedSelector, VolumeLayout,
    VolumePurpose,
};
use crate::check_runner::RecipeCheckRunner;
use crate::checks::provisioned_account::{check_keys, ProvisionedAccount, KEY_TYPE};
use td_engine::{fat, gpt};
use td_recipe::td_boot_protocol as protocol;

pub(crate) const FORGE: &str = "forge-server-x86-64";
const BUILDER: &str = "builder-server-x86-64";
const MAIL: &str = "mail-server-x86-64";
pub(crate) const STEM: &str = super::server::STEM;
pub(crate) const DEFAULT_RAW_OUT: &str = "dist/td-server-x86-64.img";
pub(crate) const DEFAULT_VHD_OUT: &str = "dist/td-server-x86-64.vhd";
pub(crate) const DEFAULT_ISO_OUT: &str = "dist/td-server-x86-64.iso";
const GIB: u64 = 1024 * 1024 * 1024;
pub(crate) const DEFAULT_DISK_GIB: u64 = 8;
/// The mail server's: it builds its own updates, and its disk cannot grow.
const MAIL_DISK_GIB: u64 = 64;
const MAX_DISK_GIB: u64 = 2048;
/// The largest disk a fixed VHD describes to Hyper-V and qemu.
const MAX_VHD_GIB: u64 = 2040;
/// Firmware and the clouds present a 512-byte logical sector to a disk
/// built from an image file.
const SECTOR_BYTES: u64 = 512;
/// A public key file larger than this is not one OpenSSH wrote.
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;
const COPY_CHUNK: usize = 1024 * 1024;
/// mkfs.btrfs sizes a volume in whole sectors of this many bytes; the
/// partition's tail past the last one stays unused.
const BTRFS_SECTOR_BYTES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerProfile {
    Standard,
    Builder,
    Forge(PathBuf),
    Mail(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerImageOptions {
    pub(crate) out: PathBuf,
    /// The primary account's name; `$USER` when not given.
    pub(crate) user: Option<String>,
    /// Public key files; the Ed25519 `~/.ssh/*.pub` when none are given.
    pub(crate) keys: Vec<PathBuf>,
    profile: ServerProfile,
    pub(crate) admin_key: Option<PathBuf>,
    /// Marks the volume a devbox's (td-forge/DEVBOXES.md, "Provisioning").
    pub(crate) devbox: bool,
    /// The disk's size; an ISO has none of its own.
    pub(crate) disk_gib: u64,
    pub(crate) format: Format,
    /// Compose from this signed release instead of building.
    pub(crate) release: Option<Source>,
    /// Update policy for the installed machine, independent of release.
    publisher: Option<(String, String)>,
}

impl ServerImageOptions {
    pub(crate) fn stem(&self) -> &'static str {
        match self.profile {
            ServerProfile::Standard => STEM,
            ServerProfile::Builder => BUILDER,
            ServerProfile::Forge(_) => FORGE,
            ServerProfile::Mail(_) => MAIL,
        }
    }

    fn mail(&self) -> Option<&Path> {
        match &self.profile {
            ServerProfile::Mail(dir) => Some(dir),
            _ => None,
        }
    }

    fn forge(&self) -> Option<&Path> {
        match &self.profile {
            ServerProfile::Forge(dir) => Some(dir),
            _ => None,
        }
    }
}

pub(crate) fn usage() -> String {
    format!(
        "usage: server-image [--out FILE] [--user NAME] [--authorized-keys FILE]... \
         [--admin-key FILE] [--builder | --forge DIR | --mail DIR | --devbox] [--size GIB] [--vhd | --iso] \
         [--from-release [--release-url URL] [--release-root FILE]] [--publisher-url URL --publisher-root FILE]\n       \
         --builder               grant the primary account KVM access on a persistent disk\n       \
         --forge DIR             build the persistent forge with operator.pub, primary,\n       \
         \x20                       backup and known_hosts (see td-forge/OPERATOR.md)\n       \
         --mail DIR              build the persistent mail server with operator.pub and\n       \
         \x20                       mail (see td-mta/SERVER.md, \"The image\")\n       \
         --devbox                mark a persistent disk a devbox's, whose sshd keeps\n       \
         \x20                       a NoCloud seed's keys (td-forge/DEVBOXES.md)\n       \
         --admin-key FILE        enroll Ed25519 admin keys, one per line\n       \
         --out FILE              where to write the image (default {DEFAULT_RAW_OUT},\n       \
         \x20                       {DEFAULT_VHD_OUT} with --vhd or {DEFAULT_ISO_OUT}\n       \
         \x20                       with --iso); an existing file is refused\n       \
         --user NAME             the account SSH admits (default $USER)\n       \
         --authorized-keys FILE  OpenSSH {KEY_TYPE} public keys it admits; repeatable\n       \
         \x20                       (default every ~/.ssh/*.pub holding only {KEY_TYPE}\n       \
         \x20                       keys, excluding admin and operator keys)\n       \
         --size GIB              the disk's size (default {DEFAULT_DISK_GIB}, {MAIL_DISK_GIB} with --mail)\n       \
         --vhd                   append a fixed-VHD footer, the disk format Azure\n       \
         \x20                       takes and AWS imports (at most {MAX_VHD_GIB} GiB)\n       \
         --iso                   boot the server installer from optical or USB media\n       \
         \x20                       and install its deployment on a separate disk\n       \
         --publisher-url URL     HTTPS repository the installed server follows\n       \
         --publisher-root FILE   its public root document (both options together,\n       \
         \x20                       raw or VHD, standard or forge server)\n       \
         --from-release          compose from the signed prebuilt release instead of\n       \
         \x20                       building the system; not with --builder or --mail\n       \
         --release-url URL       its repository: https://, loopback http:// or\n       \
         \x20                       file:/absolute/path (default {ENDPOINT})\n       \
         --release-root FILE     the root document it must verify under (default\n       \
         \x20                       the publisher's, td-update/src/official.root)"
    )
}

pub(crate) fn parse_args(args: &[String]) -> Result<ServerImageOptions, String> {
    let mut profile = ServerProfile::Standard;
    let mut out = None;
    let mut user = None;
    let mut admin_key = None;
    let mut devbox = false;
    let mut keys = Vec::new();
    let mut disk_gib = None;
    let mut format = None;
    let mut publisher_url = None;
    let mut publisher_root = None;
    let mut released = false;
    let mut source = Source::default();
    let mut rest = args.iter();
    while let Some(argument) = rest.next() {
        let mut value = |what: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{argument} needs {what}\n{}", usage()))
        };
        let twice = || format!("{argument} given twice\n{}", usage());
        match argument.as_str() {
            "--vhd" | "--iso" => {
                let chosen = if argument == "--vhd" {
                    Format::Vhd
                } else {
                    Format::Iso
                };
                if format.replace(chosen).is_some() {
                    return Err(format!(
                        "--vhd and --iso are given once, alone\n{}",
                        usage()
                    ));
                }
            }
            "--out" => {
                if out.replace(PathBuf::from(value("a file")?)).is_some() {
                    return Err(twice());
                }
            }
            "--user" => {
                if user.replace(value("a name")?).is_some() {
                    return Err(twice());
                }
            }
            "--authorized-keys" => keys.push(PathBuf::from(value("a file")?)),
            "--builder" | "--forge" | "--mail" => {
                if profile != ServerProfile::Standard {
                    return Err(
                        "--builder, --forge and --mail are mutually exclusive and cannot repeat"
                            .into(),
                    );
                }
                profile = match argument.as_str() {
                    "--forge" => ServerProfile::Forge(PathBuf::from(value("a directory")?)),
                    "--mail" => ServerProfile::Mail(PathBuf::from(value("a directory")?)),
                    _ => ServerProfile::Builder,
                };
            }
            "--devbox" => {
                if devbox {
                    return Err(twice());
                }
                devbox = true;
            }
            "--admin-key" => {
                if admin_key.is_some() {
                    return Err(twice());
                }
                admin_key = Some(PathBuf::from(value("a file")?));
            }
            "--size" => {
                let text = value("a size in GiB")?;
                let gib = text
                    .parse::<u64>()
                    .ok()
                    .filter(|gib| (1..=MAX_DISK_GIB).contains(gib))
                    .ok_or_else(|| {
                        format!("--size takes whole GiB from 1 to {MAX_DISK_GIB}, not {text:?}")
                    })?;
                if disk_gib.replace(gib).is_some() {
                    return Err(twice());
                }
            }
            "--publisher-url" => {
                if publisher_url.is_some() {
                    return Err(twice());
                }
                publisher_url = Some(value("a URL")?);
            }
            "--publisher-root" => {
                if publisher_root.is_some() {
                    return Err(twice());
                }
                publisher_root = Some(value("a file")?);
            }
            "--from-release" => {
                if std::mem::replace(&mut released, true) {
                    return Err(twice());
                }
            }
            "--release-url" => {
                if source.url.is_some() {
                    return Err(twice());
                }
                source.url = Some(value("a URL")?);
            }
            "--release-root" => {
                if source.root.is_some() {
                    return Err(twice());
                }
                source.root = Some(PathBuf::from(value("a file")?));
            }
            other => return Err(format!("unknown argument '{other}'\n{}", usage())),
        }
    }
    let format = format.unwrap_or(Format::Raw);
    if profile != ServerProfile::Standard && format == Format::Iso {
        return Err("--builder, --forge and --mail require a persistent disk".into());
    }
    if devbox && (profile != ServerProfile::Standard || format == Format::Iso) {
        return Err(td_engine::allocation::string_in(
            &Alloc::UNLIMITED,
            "--devbox marks a raw or VHD disk of the standard server",
        )
        .unwrap_or_default());
    }
    let refuse =
        |message| td_engine::allocation::string_in(&Alloc::UNLIMITED, message).unwrap_or_default();
    let publisher = match (publisher_url, publisher_root) {
        (None, None) => None,
        (Some(url), Some(root)) => {
            let builds = matches!(profile, ServerProfile::Builder | ServerProfile::Mail(_));
            if builds || format == Format::Iso {
                return Err(refuse(
                    "a publisher requires a standard or forge server disk",
                ));
            }
            let authority = url
                .strip_prefix("https://")
                .and_then(|s| s.split('/').next());
            if authority.is_none_or(str::is_empty)
                || url.len() > 2048
                || !url.bytes().all(|b| b.is_ascii_graphic())
                || url.contains(['@', '?', '#', '\\'])
            {
                return Err(refuse(
                    "expected an HTTPS publisher URL without credentials, query or fragment",
                ));
            }
            Some((url, root))
        }
        _ => return Err(refuse("give --publisher-url and --publisher-root together")),
    };
    if !released && source != Source::default() {
        return Err("--release-url and --release-root go with --from-release".into());
    }
    if released && matches!(profile, ServerProfile::Builder | ServerProfile::Mail(_)) {
        return Err("this server has no signed release; build it from source".into());
    }
    if format == Format::Iso && disk_gib.is_some() {
        return Err("--size sizes a disk; an ISO is sized by what it carries".into());
    }
    let disk_gib = disk_gib.unwrap_or(match profile {
        ServerProfile::Mail(_) => MAIL_DISK_GIB,
        _ => DEFAULT_DISK_GIB,
    });
    if format == Format::Vhd && disk_gib > MAX_VHD_GIB {
        return Err(format!(
            "a fixed VHD describes at most {MAX_VHD_GIB} GiB, not {disk_gib}"
        ));
    }
    let default_out = match format {
        Format::Raw => DEFAULT_RAW_OUT,
        Format::Vhd => DEFAULT_VHD_OUT,
        Format::Iso => DEFAULT_ISO_OUT,
    };
    Ok(ServerImageOptions {
        out: out.unwrap_or_else(|| PathBuf::from(default_out)),
        user,
        keys,
        admin_key,
        devbox,
        profile,
        disk_gib,
        format,
        release: released.then_some(source),
        publisher,
    })
}

/// The account the options name, settled before any build: `$USER` and
/// the Ed25519 keys in `~/.ssh` unless told otherwise.
pub(crate) fn account(options: &ServerImageOptions) -> Result<ProvisionedAccount, String> {
    let name = match &options.user {
        Some(name) => name.clone(),
        None => std::env::var("USER")
            .ok()
            .filter(|name| !name.is_empty())
            .ok_or("$USER is unset; name the account with --user")?,
    };
    let keys = if options.keys.is_empty() {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or("$HOME is unset; name the keys with --authorized-keys")?;
        let ssh = Path::new(&home).join(".ssh");
        let found = default_keys(&ssh)?;
        for (skipped, reason) in &found.skipped {
            println!("   [server-image] skipping {}: {reason}", skipped.display());
        }
        if found.used.is_empty() {
            return Err(format!(
                "no {KEY_TYPE} public key in {}/*.pub; name one with --authorized-keys",
                ssh.display()
            ));
        }
        for used in &found.used {
            println!("   [server-image] login candidates from {}", used.display());
        }
        found.keys
    } else {
        let mut keys = String::new();
        for path in &options.keys {
            let text = read_key_file(path)?;
            check_keys(&text).map_err(|error| format!("{}: {error}", path.display()))?;
            keys.push_str(&text);
            keys.push('\n');
        }
        keys
    };
    let admin = options
        .admin_key
        .as_deref()
        .map(read_key_file)
        .transpose()?;
    if let Some(dir) = options.forge() {
        retired_public(dir)?;
    }
    let operators = options
        .forge()
        .or(options.mail())
        .map(|dir| {
            read_key_file(&super::fixture_path(
                &Alloc::UNLIMITED,
                dir,
                "operator.pub",
            )?)
        })
        .transpose()?;
    let mut account = ProvisionedAccount::with_roles(
        options.stem(),
        &name,
        &keys,
        admin.as_deref(),
        operators.as_deref(),
        options.keys.is_empty(),
    )?;
    if let (Some(dir), Some(operators)) = (options.forge(), &operators) {
        let read = |name| read_key_file(&super::fixture_path(&Alloc::UNLIMITED, dir, name)?);
        account.enroll_forge(
            operators,
            read("primary")?,
            read("backup")?,
            read("known_hosts")?,
        )?;
        let optional = |name| {
            let path = super::fixture_path(&Alloc::UNLIMITED, dir, name)?;
            match fs::symlink_metadata(&path) {
                Ok(_) => read_key_file(&path).map(Some),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err("cannot inspect optional forge setting".into()),
            }
        };
        account.forge_web(optional("review")?, optional("listen")?.as_deref())?;
    }
    if let Some((endpoint, root)) = &options.publisher {
        let repo = std::env::current_dir().map_err(|_| "cannot locate the checkout")?;
        let builder = crate::check_runner::find_td_builder_self(&repo)?;
        check_key_path(Path::new(root))?;
        let trust = super::server_release::read_root(Path::new(root))?;
        let net = crate::warm::resolve_td_net(&builder)?;
        let status = std::process::Command::new(&net)
            .args(["release", "check-publisher", endpoint, options.stem(), root])
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|_| "could not check the publisher with td-net")?;
        if !status.success() {
            return Err("publisher URL or public root refused".into());
        }
        account.publisher = Some(Publisher {
            net,
            profile: options.stem(),
            endpoint: td_engine::allocation::string_in(&Alloc::UNLIMITED, endpoint)
                .map_err(|_| String::new())?,
            trust,
        });
    }
    if let (Some(dir), Some(operators)) = (options.mail(), &operators) {
        let settings = super::fixture_path(&Alloc::UNLIMITED, dir, "mail")?;
        account.enroll_mail(operators, read_key_file(&settings)?)?;
    }
    if options.devbox {
        account.enroll_devbox()?;
    }
    Ok(account)
}

/// A setting of the retired public origin is refused, not ignored.
fn retired_public(dir: &Path) -> Result<(), String> {
    let path = super::fixture_path(&Alloc::UNLIMITED, dir, "public")?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            Err("the forge has no public origin: remove the enrollment's public setting".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("cannot inspect optional forge setting".into()),
    }
}

struct DefaultKeys {
    keys: String,
    used: Vec<PathBuf>,
    /// Each file left out, and why.
    skipped: Vec<(PathBuf, String)>,
}

/// Every `*.pub` in `ssh` that holds only keys the account admits, in name
/// order. Any other is skipped rather than refused: a default should not
/// fail on an RSA key the operator never meant to name.
fn default_keys(ssh: &Path) -> Result<DefaultKeys, String> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(ssh).map_err(|error| format!("read {}: {error}", ssh.display()))? {
        let path = entry
            .map_err(|error| format!("read {}: {error}", ssh.display()))?
            .path();
        if path.extension().is_some_and(|extension| extension == "pub") {
            paths.push(path);
        }
    }
    paths.sort();
    let mut found = DefaultKeys {
        keys: String::new(),
        used: Vec::new(),
        skipped: Vec::new(),
    };
    for path in paths {
        let admitted = read_key_file(&path).and_then(|text| {
            check_keys(&text)?;
            Ok(text)
        });
        match admitted {
            Ok(text) => {
                found.keys.push_str(&text);
                found.keys.push('\n');
                found.used.push(path);
            }
            Err(reason) => found.skipped.push((path, reason)),
        }
    }
    Ok(found)
}

/// A key file's text, holding at least one key line. Only a regular file
/// is opened, so a FIFO named `*.pub` cannot hang the run. The granted build
/// reads it again without this process's descriptors, so no `/dev/stdin`.
fn check_key_path(path: &Path) -> Result<(), String> {
    let metadata =
        fs::metadata(path).map_err(|error| format!("inspect {}: {error}", path.display()))?;
    // The hosted build reads the file again, and this process's descriptors
    // are not there.
    if ["/dev/stdin", "/dev/fd", "/proc"]
        .iter()
        .any(|own| path.starts_with(own))
    {
        return Err("a key file must be named, not an open descriptor".into());
    }
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(())
}

fn read_key_file(path: &Path) -> Result<String, String> {
    check_key_path(path)?;
    let file = File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let mut text = String::new();
    file.take(MAX_KEY_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    if text.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "{} is larger than a public key file ({MAX_KEY_FILE_BYTES} bytes)",
            path.display()
        ));
    }
    if text
        .lines()
        .map(str::trim)
        .all(|line| line.is_empty() || line.starts_with('#'))
    {
        return Err(format!("{} holds no key", path.display()));
    }
    Ok(text)
}

/// Settle `out` before the build: nothing may be there, and its directory
/// is created.
pub(crate) fn check_out(out: &Path) -> Result<(), String> {
    let raw = out.as_os_str().as_encoded_bytes();
    if raw.ends_with(b"/") || raw.ends_with(b"/.") {
        return Err(format!("{} names a directory, not a file", out.display()));
    }
    refuse_stale(&staged_path(out)?)?;
    match fs::symlink_metadata(out) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("inspect {}: {error}", out.display())),
        Ok(_) => {
            return Err(format!(
                "{} already exists; remove it or name another --out",
                out.display()
            ))
        }
    }
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    Ok(())
}

/// `lock` is the ladder lock, held while the image is composed from the
/// ladder store.
pub(crate) fn run(
    runner: &RecipeCheckRunner,
    lock: File,
    options: &ServerImageOptions,
    account: &ProvisionedAccount,
) -> Result<(), String> {
    let stem = options.stem();
    println!(
        "   [server-image] building the td server ({stem}). An unchanged tree is\n            \
         reused whole; a cold tree builds every recipe.\n"
    );
    let inputs = ImageInputs::build_for(runner, stem)?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let scratch = Scratch {
        dir: create_scratch_dir(runner.scratch_dir(), &SEQ)?,
    };
    let identity = root_owned_identity(runner)?;
    let (staged, id) = stage(
        runner.admission,
        &inputs,
        &identity,
        options,
        account,
        &scratch.dir,
    )?;
    drop(lock);
    finish(&staged, options, account, &id)
}

/// The same image from a signed release's deployment, building no recipe.
/// `repo` is the checkout and `home` keeps the release state.
pub(crate) fn run_released(
    admission: &Alloc,
    repo: &Path,
    home: &Path,
    options: &ServerImageOptions,
    account: &ProvisionedAccount,
) -> Result<(), String> {
    let source = options.release.as_ref().ok_or("no release was named")?;
    let fetched = super::server_release::fetch(repo, home, source, options.stem(), account)?;
    let (staged, id) = stage(
        admission,
        &fetched.inputs,
        &fetched.identity,
        options,
        account,
        &fetched.work.dir,
    )?;
    if let Err(error) = fetched.is_deployment(&id) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    finish(&staged, options, account, &id)?;
    // Last, where a reader of the result sees it.
    super::server_release::warn_of_other_source(repo, &fetched.commit);
    Ok(())
}

/// Compose and discard a disk from `deployment` by the path `--from-release`
/// takes, out of a repository in `work` signed with throwaway keys: what an
/// operator would get, before anything selects the real release. Answers the
/// bytes a host with an empty object cache downloads, metadata included.
pub(crate) fn rehearse(
    admission: &Alloc,
    repo: &Path,
    stem: &str,
    commit: &str,
    deployment: &Path,
    work: &Path,
) -> Result<u64, String> {
    let account = ProvisionedAccount::rehearsal(stem)?;
    let _work = super::server_release::fresh_work(work)?;
    let (fetched, bytes) =
        super::server_release::rehearse(repo, work, stem, commit, deployment, &account)?;
    let options = ServerImageOptions {
        out: super::fixture_path(admission, work, "server.img")?,
        user: None,
        keys: Vec::new(),
        profile: ServerProfile::Standard,
        admin_key: None,
        devbox: false,
        disk_gib: DEFAULT_DISK_GIB,
        format: Format::Raw,
        release: None,
        publisher: None,
    };
    let (_, id) = stage(
        admission,
        &fetched.inputs,
        &fetched.identity,
        &options,
        &account,
        &fetched.work.dir,
    )?;
    fetched.is_deployment(&id)?;
    Ok(bytes)
}

/// Compose the image beside its destination, returning it and its
/// deployment ID.
fn stage(
    admission: &Alloc,
    inputs: &ImageInputs,
    identity: &RunVolume,
    options: &ServerImageOptions,
    account: &ProvisionedAccount,
    scratch: &Path,
) -> Result<(PathBuf, String), String> {
    let staged = staged_path(&options.out)?;
    refuse_stale(&staged)?;
    let disk_bytes = options
        .disk_gib
        .checked_mul(GIB)
        .ok_or("the disk size overflows")?;
    let id = match options.format {
        Format::Iso => compose_iso(admission, inputs, account, scratch, &staged)?,
        format => {
            compose(
                admission,
                inputs,
                identity,
                account,
                Disk::Published {
                    bytes: disk_bytes,
                    format,
                },
                scratch,
                &staged,
            )?
            .initial_id
        }
    };
    Ok((staged, id))
}

fn finish(
    staged: &Path,
    options: &ServerImageOptions,
    account: &ProvisionedAccount,
    id: &str,
) -> Result<(), String> {
    publish(staged, &options.out, Admitted::Absent)?;
    let (what, boot) = match options.format {
        Format::Iso => (
            "a live medium".to_string(),
            "Boot this medium under UEFI with 4 GiB of RAM. The local console installer\n            \
             writes the server and its SSH grants to the disk you confirm.",
        ),
        _ => (
            format!("{} GiB", options.disk_gib),
            "Boot it under UEFI firmware with Secure Boot off.",
        ),
    };
    println!(
        "   [server-image] wrote {} (deployment {id}): {what}, account {:?} with {} SSH key(s).\n            \
         {boot}",
        options.out.display(),
        account.name(),
        account.key_count()
    );
    Ok(())
}

/// The build outputs an image is composed from.
pub(crate) struct ImageInputs {
    pub(crate) kernel: PathBuf,
    pub(crate) selector: VerifiedSelector,
    pub(crate) deployment: PathBuf,
    pub(crate) mkfs: PathBuf,
    pub(crate) btrfs: PathBuf,
    /// The td-https that checks a forge's HTTPS enrollment.
    pub(super) gateway: Option<PathBuf>,
}

impl ImageInputs {
    pub(crate) fn build(runner: &RecipeCheckRunner) -> Result<Self, String> {
        Self::build_for(runner, STEM)
    }
    pub(super) fn build_for(runner: &RecipeCheckRunner, stem: &str) -> Result<Self, String> {
        let (kernel, selector, deployment) = build_system_stem(runner, stem)?;
        let (mkfs, btrfs) = build_btrfs_tools(runner)?;
        let gateway = if stem == FORGE {
            let output = super::native_server::output(runner, "td-https")?;
            Some(super::fixture_path(
                runner.admission,
                &output,
                "bin/td-https",
            )?)
        } else {
            None
        };
        Ok(Self {
            gateway,
            kernel,
            selector,
            deployment,
            mkfs,
            btrfs,
        })
    }
}

/// A volume identity whose files are guest root's, as an image's must be.
pub(crate) fn root_owned_identity(runner: &RecipeCheckRunner) -> Result<RunVolume, String> {
    RunVolume::generate_root_owned(PathBuf::from(runner.builder_command().get_program()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Raw,
    Vhd,
    /// A live medium (td-install/MEDIA.md "Live boot"), not a disk.
    Iso,
}

/// Write the live medium to `out`, which must not exist, returning the
/// deployment id: build-iso's medium of the server deployment, carrying the
/// account as a provision, which td-boot's live seed stages into the RAM
/// volume's `@var`.
pub(crate) fn compose_iso(
    admission: &Alloc,
    inputs: &ImageInputs,
    account: &ProvisionedAccount,
    scratch: &Path,
    out: &Path,
) -> Result<String, String> {
    let LiveMedium {
        id,
        selector,
        mut payloads,
    } = live_medium(admission, &inputs.selector, &inputs.deployment, scratch)?;
    let provision = scratch.join("provision");
    fs::write(&provision, account.provision())
        .map_err(|error| format!("write {}: {error}", provision.display()))?;
    payloads.push((protocol::MEDIA_PROVISION_NAME, provision));
    if let Some(key) = account.admin_key() {
        let path = super::fixture_path(admission, scratch, "admin.pub")?;
        fs::write(&path, key).map_err(|e| {
            td_engine::allocation::format_in(
                admission,
                format_args!("write {}: {e}", path.display()),
            )
            .unwrap_or_default()
        })?;
        td_engine::allocation::push_in(
            admission,
            &mut payloads,
            (protocol::MEDIA_ADMIN_KEY_NAME, path),
        )
        .map_err(|_| String::new())?;
    }
    // The writer refuses an existing name; settled here, a failure after
    // this can only be one the writer reached by creating `out` itself.
    match fs::symlink_metadata(out) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("inspect {}: {error}", out.display())),
        Ok(_) => return Err(format!("{} already exists", out.display())),
    }
    if let Err(error) = media::write_image_with_payloads(out, &inputs.kernel, &selector, &payloads)
    {
        // Nothing was there, so this removes only the writer's own
        // publication, which its final sync can follow.
        let _ = fs::remove_file(out);
        return Err(error);
    }
    Ok(id)
}

pub(super) enum Disk<'a> {
    Published { bytes: u64, format: Format },
    ForgeLoopback { private: &'a Path, public: &'a Path },
}

/// Write the image to `out`, which must not exist, returning the
/// deployment IDs. `scratch` holds the volume until it is copied in.
pub(super) fn compose(
    admission: &Alloc,
    inputs: &ImageInputs,
    identity: &RunVolume,
    account: &ProvisionedAccount,
    disk: Disk<'_>,
    scratch: &Path,
    out: &Path,
) -> Result<super::VolumeFixture, String> {
    let (disk_bytes, format, layout) = match disk {
        Disk::Published { bytes, format } => (bytes, format, VolumeLayout::Basic),
        Disk::ForgeLoopback { private, public } => (
            DEFAULT_DISK_GIB * GIB,
            Format::Raw,
            VolumeLayout::ForgeLoopback {
                admission,
                private,
                public,
            },
        ),
    };
    if format == Format::Iso {
        return Err("a live medium is composed by compose_iso, not as a disk".into());
    }
    account.validate_web(inputs.gateway.as_deref())?;
    let plan = DiskPlan::new(disk_bytes)?;
    let volume = scratch.join("server-image-volume.btrfs");
    let partition_bytes = plan.volume_bytes()?;
    let volume_bytes = partition_bytes - partition_bytes % BTRFS_SECTOR_BYTES;
    let fixture = create_persistent_volume_layout(
        &inputs.deployment,
        &inputs.mkfs,
        &inputs.btrfs,
        &volume,
        layout,
        false,
        identity,
        TestProbes::NONE,
        VolumePurpose::Image {
            bytes: volume_bytes,
        },
        None,
        Some(account),
        None,
    )?;
    let selector = provision_selector(admission, &inputs.selector, scratch, identity)?;
    let id = crate::sha256::sha256_file(&inputs.deployment.join(protocol::MANIFEST_NAME))
        .map_err(|error| format!("hash the deployment manifest: {error}"))?;
    if id != fixture.initial_id {
        return Err("deployment changed during disk composition".into());
    }

    let mut random = [0u8; 52];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut random))
        .map_err(|error| format!("read /dev/urandom for the disk identity: {error}"))?;
    let (guids, serial) = random
        .split_first_chunk::<48>()
        .ok_or("short disk identity")?;
    let guid = |index: usize| -> Result<gpt::Guid, String> {
        let bytes: [u8; 16] = guids
            .get(index * 16..(index + 1) * 16)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or("short disk identity")?;
        Ok(v4_guid(bytes))
    };
    let serial: [u8; 4] = serial.try_into().map_err(|_| "short ESP serial")?;
    let disk_guid = guid(0)?;
    let layout = plan.layout(disk_guid, guid(1)?, guid(2)?);
    let table = gpt::build(&layout)?;

    let image = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(out)
        .map_err(|error| format!("create {}: {error}", out.display()))?;
    // This call created `out`, so a failure removes only its own image.
    let written = (|| {
        image
            .set_len(disk_bytes)
            .map_err(|error| format!("size {}: {error}", out.display()))?;
        let write = |offset: u64, bytes: &[u8]| {
            image
                .write_all_at(bytes, offset)
                .map_err(|error| format!("write {} at {offset}: {error}", out.display()))
        };
        write(table.primary_offset, &table.primary)?;
        write(table.backup_offset, &table.backup)?;
        write_esp(
            &image,
            out,
            &plan,
            u32::from_le_bytes(serial),
            inputs,
            &selector,
        )?;
        copy_volume(&volume, volume_bytes, &image, out, plan.volume_offset()?)?;
        fs::remove_file(&volume)
            .map_err(|error| format!("remove {}: {error}", volume.display()))?;
        if format == Format::Vhd {
            write_vhd_footer(&image, out, disk_bytes, disk_guid.0)?;
        }
        image
            .sync_all()
            .map_err(|error| format!("sync {}: {error}", out.display()))
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(out);
        return Err(error);
    }
    Ok(fixture)
}

/// Append the footer that makes the `disk_bytes` raw disk in `image` a
/// fixed VHD.
fn write_vhd_footer(
    image: &File,
    out: &Path,
    disk_bytes: u64,
    unique_id: [u8; 16],
) -> Result<(), String> {
    let len = image
        .metadata()
        .map_err(|error| format!("stat {}: {error}", out.display()))?
        .len();
    if len != disk_bytes {
        return Err(format!(
            "{} is {len} bytes, not the {disk_bytes}-byte disk its footer describes",
            out.display()
        ));
    }
    image
        .write_all_at(&vhd_footer(disk_bytes, unique_id), disk_bytes)
        .map_err(|error| format!("write the VHD footer of {}: {error}", out.display()))
}

/// td-install's partition plan (td-install/DESIGN.md §4) at a 512-byte
/// sector: the ESP at 1 MiB and the volume from the next MiB to the last
/// usable LBA.
#[derive(Debug, PartialEq, Eq)]
struct DiskPlan {
    disk_sectors: u64,
    esp_start: u64,
    esp_end: u64,
    volume_start: u64,
    volume_end: u64,
}

impl DiskPlan {
    fn new(disk_bytes: u64) -> Result<Self, String> {
        if !disk_bytes.is_multiple_of(protocol::PARTITION_ALIGN_BYTES) {
            return Err(format!(
                "a {disk_bytes}-byte disk is not whole {}-byte units",
                protocol::PARTITION_ALIGN_BYTES
            ));
        }
        let align = protocol::PARTITION_ALIGN_BYTES / SECTOR_BYTES;
        let disk_sectors = disk_bytes / SECTOR_BYTES;
        let last_usable = gpt::last_usable_lba(SECTOR_BYTES, disk_sectors)?;
        let first_usable = gpt::first_usable_lba(SECTOR_BYTES)?;
        let align_up = |lba: u64| lba.div_ceil(align).checked_mul(align);
        let esp_start = align_up(first_usable).ok_or("the ESP start overflows")?;
        let esp_end = esp_start + protocol::ESP_BYTES / SECTOR_BYTES - 1;
        let volume_start = align_up(esp_end + 1).ok_or("the volume start overflows")?;
        let plan = Self {
            disk_sectors,
            esp_start,
            esp_end,
            volume_start,
            volume_end: last_usable,
        };
        let volume_bytes = plan.volume_bytes()?;
        if volume_bytes < protocol::MIN_VOLUME_BYTES {
            return Err(format!(
                "a {disk_bytes}-byte disk leaves a {volume_bytes}-byte td volume, and it needs \
                 at least {}",
                protocol::MIN_VOLUME_BYTES
            ));
        }
        Ok(plan)
    }

    fn volume_bytes(&self) -> Result<u64, String> {
        self.volume_end
            .checked_sub(self.volume_start)
            .and_then(|sectors| sectors.checked_add(1))
            .and_then(|sectors| sectors.checked_mul(SECTOR_BYTES))
            .ok_or_else(|| "the disk holds no volume after its ESP".to_string())
    }

    fn volume_offset(&self) -> Result<u64, String> {
        self.volume_start
            .checked_mul(SECTOR_BYTES)
            .ok_or_else(|| "the volume offset overflows".to_string())
    }

    fn layout(&self, disk: gpt::Guid, esp: gpt::Guid, volume: gpt::Guid) -> gpt::Layout {
        gpt::Layout {
            sector_size: SECTOR_BYTES,
            disk_sectors: self.disk_sectors,
            disk_guid: disk,
            align_sectors: protocol::PARTITION_ALIGN_BYTES / SECTOR_BYTES,
            partitions: vec![
                gpt::Partition {
                    type_guid: gpt::TYPE_ESP,
                    unique_guid: esp,
                    start_lba: self.esp_start,
                    end_lba: self.esp_end,
                    attributes: 0,
                    name: protocol::ESP_PARTITION_NAME.to_string(),
                },
                gpt::Partition {
                    type_guid: gpt::TYPE_LINUX_FS,
                    unique_guid: volume,
                    start_lba: self.volume_start,
                    end_lba: self.volume_end,
                    attributes: 0,
                    name: protocol::VOLUME_PARTITION_NAME.to_string(),
                },
            ],
        }
    }
}

/// Version 4 and the RFC 4122 variant, in GPT's mixed-endian layout.
fn v4_guid(mut bytes: [u8; 16]) -> gpt::Guid {
    if let Some(byte) = bytes.get_mut(7) {
        *byte = (*byte & 0x0f) | 0x40;
    }
    if let Some(byte) = bytes.get_mut(8) {
        *byte = (*byte & 0x3f) | 0x80;
    }
    gpt::Guid(bytes)
}

/// Format the ESP over the image's zeroed space and stream the kernel and
/// selector into the places the formatter gave them.
fn write_esp(
    image: &File,
    out: &Path,
    plan: &DiskPlan,
    serial: u32,
    inputs: &ImageInputs,
    selector: &Path,
) -> Result<(), String> {
    let kernel_len = file_len(&inputs.kernel)?;
    let selector_len = file_len(selector)?;
    let initrd_name = protocol::EFI_INITRD_PATH
        .rsplit('\\')
        .next()
        .ok_or("the EFI initrd path names no file")?;
    let volume = fat::Volume {
        bytes_per_sector: SECTOR_BYTES as u32,
        total_sectors: plan.esp_end - plan.esp_start + 1,
        hidden_sectors: u32::try_from(plan.esp_start).map_err(|_| "the ESP starts too far")?,
        volume_id: serial,
        label: protocol::ESP_VOLUME_LABEL.to_string(),
        sectors_per_cluster: None,
        root: vec![(
            "EFI".into(),
            fat::Node::Dir(vec![(
                "BOOT".into(),
                fat::Node::Dir(vec![
                    (
                        protocol::EFI_BOOT_FILE.into(),
                        fat::Node::Stream(kernel_len),
                    ),
                    (initrd_name.into(), fat::Node::Stream(selector_len)),
                ]),
            )]),
        )],
    };
    let esp = fat::build(&volume)?;
    let esp_offset = plan
        .esp_start
        .checked_mul(SECTOR_BYTES)
        .ok_or("the ESP offset overflows")?;
    for extent in &esp.extents {
        image
            .write_all_at(&extent.bytes, esp_offset + extent.offset)
            .map_err(|error| format!("write the ESP into {}: {error}", out.display()))?;
    }
    let kernel_path = format!("\\EFI\\BOOT\\{}", protocol::EFI_BOOT_FILE);
    let payloads = [
        (kernel_path.as_str(), inputs.kernel.as_path(), kernel_len),
        (protocol::EFI_INITRD_PATH, selector, selector_len),
    ];
    if esp.placements.len() != payloads.len() {
        return Err("the ESP placed files the image does not carry".into());
    }
    for (name, source, len) in payloads {
        let placement = esp
            .placements
            .iter()
            .find(|placement| placement.path == name)
            .filter(|placement| placement.len == len)
            .ok_or_else(|| format!("the ESP has no {len}-byte placement for {name}"))?;
        copy_at(source, len, image, out, esp_offset + placement.offset)?;
    }
    Ok(())
}

fn file_len(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| format!("stat {}: {error}", path.display()))
}

/// Copy exactly `len` bytes of `source` to `offset` in the image.
fn copy_at(source: &Path, len: u64, image: &File, out: &Path, offset: u64) -> Result<(), String> {
    let mut input =
        File::open(source).map_err(|error| format!("open {}: {error}", source.display()))?;
    let mut target = image
        .try_clone()
        .map_err(|error| format!("reopen {}: {error}", out.display()))?;
    target
        .seek(SeekFrom::Start(offset))
        .map_err(|error| format!("seek {}: {error}", out.display()))?;
    let copied = std::io::copy(&mut (&mut input).take(len), &mut target)
        .map_err(|error| format!("copy {} into {}: {error}", source.display(), out.display()))?;
    let mut extra = [0u8; 1];
    if copied != len || input.read(&mut extra).map_err(|error| error.to_string())? != 0 {
        return Err(format!(
            "{} changed size while it was copied",
            source.display()
        ));
    }
    target
        .flush()
        .map_err(|error| format!("write {}: {error}", out.display()))
}

/// Copy the volume into its partition, leaving its zero runs as holes so the
/// image stays as sparse as the volume.
fn copy_volume(
    volume: &Path,
    volume_bytes: u64,
    image: &File,
    out: &Path,
    offset: u64,
) -> Result<(), String> {
    let len = file_len(volume)?;
    if len != volume_bytes {
        return Err(format!(
            "mkfs.btrfs made a {len}-byte volume where {volume_bytes} bytes were asked"
        ));
    }
    let mut input =
        File::open(volume).map_err(|error| format!("open {}: {error}", volume.display()))?;
    let mut chunk = vec![0u8; COPY_CHUNK];
    let mut at = 0u64;
    while at < len {
        let want = usize::try_from((len - at).min(COPY_CHUNK as u64))
            .map_err(|_| "chunk size overflows")?;
        let buffer = chunk.get_mut(..want).ok_or("chunk out of range")?;
        input
            .read_exact(buffer)
            .map_err(|error| format!("read {}: {error}", volume.display()))?;
        if buffer.iter().any(|byte| *byte != 0) {
            image
                .write_all_at(buffer, offset + at)
                .map_err(|error| format!("write the volume into {}: {error}", out.display()))?;
        }
        at += want as u64;
    }
    Ok(())
}

/// Virtual PC's fixed-disk footer (Microsoft's VHD format specification
/// 1.0): the raw disk followed by these 512 bytes is a fixed VHD whose
/// current size is the disk. Big-endian throughout.
fn vhd_footer(disk_bytes: u64, unique_id: [u8; 16]) -> Vec<u8> {
    const FEATURES_RESERVED: u32 = 2;
    const VERSION: u32 = 0x0001_0000;
    const NO_DATA_OFFSET: u64 = u64::MAX;
    const FIXED_DISK: u32 = 2;
    const CHECKSUM_AT: usize = 64;
    // The largest CHS geometry, as `qemu-img -o force_size` writes it:
    // every reader, Virtual PC's CHS-sized table included, then takes the
    // size field as the disk's size. A real geometry would size the disk to
    // whole cylinders, short of the backup GPT.
    const MAX_GEOMETRY: [u8; 4] = [0xff, 0xff, 0x10, 0xff];
    let mut footer = Vec::with_capacity(512);
    footer.extend_from_slice(b"conectix");
    footer.extend_from_slice(&FEATURES_RESERVED.to_be_bytes());
    footer.extend_from_slice(&VERSION.to_be_bytes());
    footer.extend_from_slice(&NO_DATA_OFFSET.to_be_bytes());
    // Seconds since 2000: zero, so the footer depends only on the disk.
    footer.extend_from_slice(&0u32.to_be_bytes());
    footer.extend_from_slice(b"td  ");
    footer.extend_from_slice(&VERSION.to_be_bytes());
    footer.extend_from_slice(b"Wi2k");
    footer.extend_from_slice(&disk_bytes.to_be_bytes());
    footer.extend_from_slice(&disk_bytes.to_be_bytes());
    footer.extend_from_slice(&MAX_GEOMETRY);
    footer.extend_from_slice(&FIXED_DISK.to_be_bytes());
    footer.extend_from_slice(&0u32.to_be_bytes());
    footer.extend_from_slice(&unique_id);
    footer.resize(512, 0);
    let checksum = vhd_checksum(&footer);
    if let Some(field) = footer.get_mut(CHECKSUM_AT..CHECKSUM_AT + 4) {
        field.copy_from_slice(&checksum.to_be_bytes());
    }
    footer
}

/// The one's complement of the byte sum, the checksum field counted as zero.
fn vhd_checksum(footer: &[u8]) -> u32 {
    let sum = footer
        .iter()
        .enumerate()
        .filter(|(index, _)| !(64..68).contains(index))
        .fold(0u32, |sum, (_, byte)| sum.wrapping_add(u32::from(*byte)));
    !sum
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn disk_publisher_is_explicit_and_independent_of_the_composition_source() {
        let pair = [
            "--publisher-url",
            "https://mirror.example/td",
            "--publisher-root",
            "trust",
        ];
        for choices in [
            vec![],
            vec![
                "--vhd",
                "--forge",
                "cfg",
                "--from-release",
                "--release-url",
                "file:/source",
            ],
        ] {
            let image = parse_args(&args(&[choices.as_slice(), &pair].concat())).unwrap();
            assert_eq!(image.publisher, Some((pair[1].into(), pair[3].into())));
            assert_eq!(image.stem(), if choices.is_empty() { STEM } else { FORGE });
        }
        for bad in [
            vec!["--builder"],
            vec!["--mail", "cfg"],
            vec!["--iso"],
            pair.to_vec(),
        ] {
            assert!(parse_args(&args(&[bad.as_slice(), &pair].concat())).is_err());
        }
        assert!(parse_args(&args(&pair[..2])).is_err());
        assert!(parse_args(&args(&pair[2..])).is_err());
        for bad in [
            "https://",
            "https:///x",
            "file:/a",
            "https://a\nb",
            "https://user@host",
            "https://host?a",
        ] {
            assert!(parse_args(&args(&[pair[0], bad, pair[2], pair[3]])).is_err());
        }
    }

    #[test]
    fn arguments_default_and_refuse_ambiguity() {
        assert_eq!(
            parse_args(&[]).unwrap(),
            ServerImageOptions {
                out: PathBuf::from(DEFAULT_RAW_OUT),
                user: None,
                keys: Vec::new(),
                profile: ServerProfile::Standard,
                admin_key: None,
                devbox: false,
                disk_gib: DEFAULT_DISK_GIB,
                format: Format::Raw,
                release: None,
                publisher: None,
            }
        );
        assert_eq!(
            parse_args(&args(&[
                "--vhd",
                "--user",
                "ada",
                "--authorized-keys",
                "a.pub",
                "--authorized-keys",
                "b.pub",
                "--admin-key",
                "admin.pub",
                "--size",
                "16",
            ]))
            .unwrap(),
            ServerImageOptions {
                out: PathBuf::from(DEFAULT_VHD_OUT),
                user: Some("ada".into()),
                keys: vec![PathBuf::from("a.pub"), PathBuf::from("b.pub")],
                profile: ServerProfile::Standard,
                admin_key: Some(PathBuf::from("admin.pub")),
                devbox: false,
                disk_gib: 16,
                format: Format::Vhd,
                release: None,
                publisher: None,
            }
        );
        assert_eq!(
            parse_args(&args(&["--iso"])).unwrap().out,
            PathBuf::from(DEFAULT_ISO_OUT)
        );
        let mail = parse_args(&args(&["--mail", "config"])).unwrap();
        assert_eq!((mail.stem(), mail.disk_gib), (MAIL, 64));
        let mail = parse_args(&args(&["--size", "128", "--mail", "config"])).unwrap();
        assert_eq!(mail.disk_gib, 128);
        let forge = parse_args(&args(&["--forge", "config"])).unwrap();
        assert_eq!((forge.stem(), forge.disk_gib), (FORGE, DEFAULT_DISK_GIB));
        for options in [vec!["--devbox"], vec!["--vhd", "--devbox", "--size", "16"]] {
            let image = parse_args(&args(&options)).unwrap();
            assert!(image.devbox, "{options:?}");
            assert_eq!(image.stem(), STEM);
        }
        let image = parse_args(&args(&[
            "--forge",
            "config",
            "--from-release",
            "--release-url",
            "file:/r",
            "--release-root",
            "root",
        ]))
        .unwrap();
        assert_eq!(image.stem(), FORGE);
        assert_eq!(
            image.release,
            Some(Source {
                url: Some("file:/r".into()),
                root: Some(PathBuf::from("root")),
            })
        );
        assert_eq!(
            parse_args(&args(&["--from-release"])).unwrap().release,
            Some(Source::default())
        );
        for options in [vec!["--builder"], vec!["--vhd", "--builder"]] {
            let image = parse_args(&args(&options)).unwrap();
            assert_eq!(image.stem(), "builder-server-x86-64");
            assert!(image.forge().is_none());
        }
        for bad in [
            vec!["--from-release", "--builder"],
            vec!["--from-release", "--from-release"],
            vec!["--from-release", "--release-url"],
            vec!["--release-url", "file:/r"],
            vec!["--release-root", "root"],
            vec![
                "--from-release",
                "--release-root",
                "a",
                "--release-root",
                "b",
            ],
            vec!["--builder", "--iso"],
            vec!["--builder", "--builder"],
            vec!["--builder", "--forge", "config"],
            vec!["--forge", "config", "--builder"],
            vec!["--forge", "dir", "--iso"],
            vec!["--forge", "a", "--forge", "b"],
            vec!["--devbox", "--iso"],
            vec!["--devbox", "--devbox"],
            vec!["--devbox", "--builder"],
            vec!["--forge", "c", "--devbox"],
            vec!["--forge", "c", "--mail", "m"],
            vec!["--mail", "m", "--builder"],
            vec!["--mail", "m", "--mail", "m"],
            vec!["--mail", "m", "--iso"],
            vec!["--mail", "m", "--devbox"],
            vec!["--mail", "m", "--from-release"],
            vec!["--out"],
            vec!["--out", "a", "--out", "b"],
            vec!["--user", "a", "--user", "b"],
            vec!["--size", "0"],
            vec!["--size", "4097"],
            vec!["--size", "8", "--size", "9"],
            vec!["--size", "1.5"],
            vec!["--size", "2041", "--vhd"],
            vec!["--vhd", "--iso"],
            vec!["--iso", "--iso"],
            vec!["--iso", "--size", "8"],
            vec!["x.img"],
        ] {
            assert!(parse_args(&args(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_plan_is_td_installs_layout() {
        let plan = DiskPlan::new(DEFAULT_DISK_GIB * GIB).unwrap();
        assert_eq!(plan.esp_start, 2048);
        assert_eq!(
            (plan.esp_end - plan.esp_start + 1) * SECTOR_BYTES,
            protocol::ESP_BYTES
        );
        assert_eq!(plan.volume_start, 2048 + protocol::ESP_BYTES / SECTOR_BYTES);
        assert_eq!(
            plan.volume_end,
            gpt::last_usable_lba(SECTOR_BYTES, plan.disk_sectors).unwrap()
        );
        let table =
            gpt::build(&plan.layout(v4_guid([1; 16]), v4_guid([2; 16]), v4_guid([3; 16]))).unwrap();
        let parsed = gpt::parse(&table.primary, &table.backup, SECTOR_BYTES).unwrap();
        let names: Vec<&str> = parsed.partitions.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                protocol::ESP_PARTITION_NAME,
                protocol::VOLUME_PARTITION_NAME
            ]
        );
        assert_eq!(
            table.backup_offset + table.backup.len() as u64,
            DEFAULT_DISK_GIB * GIB
        );
        // A disk whose volume cannot hold two deployments is refused.
        assert!(DiskPlan::new(5 * GIB).is_err());
        assert!(DiskPlan::new(DEFAULT_DISK_GIB * GIB + 512).is_err());
    }

    #[test]
    fn the_vhd_footer_matches_the_specification() {
        // A fixed footer qemu-img wrote for an 8 GiB disk, up to its zero tail.
        let qemu: [u8; 85] = [
            0x63, 0x6f, 0x6e, 0x65, 0x63, 0x74, 0x69, 0x78, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01,
            0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x32, 0x71, 0x78, 0x86,
            0x71, 0x65, 0x6d, 0x32, 0x00, 0x05, 0x00, 0x03, 0x57, 0x69, 0x32, 0x6b, 0x00, 0x00,
            0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
            0xff, 0xff, 0x10, 0xff, 0x00, 0x00, 0x00, 0x02, 0xff, 0xff, 0xe6, 0xce, 0x5e, 0xb0,
            0x41, 0x21, 0xd1, 0x6c, 0x4b, 0x26, 0x83, 0x6b, 0x03, 0x77, 0x28, 0x7c, 0x2f, 0xf2,
            0x00,
        ];
        let mut reference = qemu.to_vec();
        reference.resize(512, 0);
        assert_eq!(vhd_checksum(&reference), 0xffff_e6ce);

        let footer = vhd_footer(8 * GIB, [7; 16]);
        assert_eq!(footer.len(), 512);
        assert_eq!(&footer[..16], &reference[..16]);
        assert_eq!(&footer[40..56], &reference[40..56]);
        assert_eq!(&footer[56..64], &reference[56..64]);
        assert_eq!(
            u32::from_be_bytes(footer[64..68].try_into().unwrap()),
            vhd_checksum(&footer)
        );
        assert_eq!(&footer[68..84], &[7; 16]);
        assert!(footer[84..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn the_vhd_footer_follows_exactly_the_disk() {
        let dir = crate::test_temp::TempDir::new("td-server-image-vhd").unwrap();
        let path = dir.path().join("disk.vhd");
        let image = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let disk = 2 * 1024 * 1024;
        image.set_len(disk).unwrap();
        write_vhd_footer(&image, &path, disk, [9; 16]).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, disk + 512);
        let footer = &bytes[disk as usize..];
        assert_eq!(&footer[..8], b"conectix");
        assert_eq!(u64::from_be_bytes(footer[48..56].try_into().unwrap()), disk);
        assert_eq!(footer, vhd_footer(disk, [9; 16]).as_slice());
        // A second footer would describe a disk that already has one.
        assert!(write_vhd_footer(&image, &path, disk, [9; 16]).is_err());
    }

    #[test]
    fn default_keys_take_only_ed25519_files() {
        let dir = crate::test_temp::TempDir::new("td-server-image-keys").unwrap();
        let ed25519 =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl a";
        fs::write(dir.path().join("b.pub"), format!("{ed25519}\n")).unwrap();
        fs::write(dir.path().join("a.pub"), "ssh-rsa AAAA a\n").unwrap();
        fs::write(
            dir.path().join("c.pub"),
            format!("{ed25519}\nssh-rsa AAAA b\n"),
        )
        .unwrap();
        fs::write(dir.path().join("d.pub"), "# nothing\n").unwrap();
        fs::create_dir(dir.path().join("e.pub")).unwrap();
        fs::write(dir.path().join("id_ed25519"), "private").unwrap();
        let found = default_keys(dir.path()).unwrap();
        assert_eq!(found.used, [dir.path().join("b.pub")]);
        let skipped: Vec<_> = found.skipped.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(
            skipped,
            ["a.pub", "c.pub", "d.pub", "e.pub"].map(|name| dir.path().join(name))
        );
        assert!(
            found.skipped[1].1.contains("line 2"),
            "{:?}",
            found.skipped[1]
        );
        assert_eq!(found.keys, format!("{ed25519}\n\n"));
    }

    #[test]
    fn a_leftover_public_origin_setting_is_refused() {
        let dir = crate::test_temp::TempDir::new("server-image-public").unwrap();
        assert!(retired_public(dir.path()).is_ok());
        fs::write(dir.path().join("public"), b"public.tdlinux.org").unwrap();
        let error = retired_public(dir.path()).unwrap_err();
        assert!(error.contains("no public origin"), "{error}");
    }
}
