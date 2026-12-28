//! `server-image --from-release`: the image's inputs from a signed release
//! (net/RELEASES.md) instead of the recipe graph. td-net admits the bundle;
//! nothing in it runs here. The host's cargo builds the tools composition
//! runs, and the stock selector is copied out of the verified root.

use std::fs::{self, File};
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::server_image::ImageInputs;
use super::{fixture_path, is_executable, verify_deployment, RunVolume, Scratch, VerifiedSelector};
use crate::checks::provisioned_account::ProvisionedAccount;
use td_engine::allocation::{format_in, Alloc};
use td_recipe::td_boot_protocol as protocol;

/// td-admin's repository and root (td-update/src/admin.rs).
pub(super) const ENDPOINT: &str = "https://releases.tdlinux.org";
/// Read from the checkout, whose td-net and tools are built and run here too.
const ROOT: &str = "td-update/src/official.root";
/// The release protocol's bound on a root document.
const MAX_ROOT_BYTES: u64 = 16 * 1024;
/// The unit table in a root, and the line by which its devbox units read the
/// marker `--devbox` writes (recipes/src/recipes/system-x86-64.rs).
const UNITS: &str = "etc/td-svc.conf";
const DEVBOX_CONDITION: &str = "condition-path=/var/lib/td/devbox";

/// Where a release comes from and whom it must be signed for.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub(super) url: Option<String>,
    pub(super) root: Option<PathBuf>,
}

fn failed(what: &str, path: &Path, error: impl std::fmt::Display) -> String {
    format_in(
        &Alloc::UNLIMITED,
        format_args!("{what} {}: {error}", path.display()),
    )
    .unwrap_or_default()
}

/// Private initial policy for the guest. Never copy host replay state.
pub(crate) struct Publisher {
    pub(super) net: PathBuf,
    pub(super) profile: &'static str,
    pub(super) endpoint: String,
    pub(super) trust: String,
}

impl Publisher {
    pub(crate) fn stage(&self, seed: &Path) -> Result<(), String> {
        let dir = fixture_path(&Alloc::UNLIMITED, seed, "@var/lib/td-admin/releases")?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .and_then(|()| fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)))
            .map_err(|e| failed("create", &dir, e))?;
        let write = |name, bytes: &[u8]| {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let file = fixture_path(&Alloc::UNLIMITED, &dir, name)?;
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
                .and_then(|mut f| f.write_all(bytes))
                .map_err(|e| failed("write", &file, e))?;
            Ok::<_, String>(file)
        };
        let root = write("root", self.trust.as_bytes())?;
        let state = fixture_path(&Alloc::UNLIMITED, &dir, "state")?;
        let status = Command::new(&self.net)
            .args(["release", "init"])
            .arg(&state)
            .arg(&root)
            .arg(self.profile)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| failed("initialize publisher with", &self.net, e))?;
        if !status.success() {
            return Err(failed("initialize guest publisher under", &root, status));
        }
        let endpoint = format_in(&Alloc::UNLIMITED, format_args!("{}\n", self.endpoint))
            .map_err(|_| String::new())?;
        write("endpoint", endpoint.as_bytes())?;
        Ok(())
    }
}

/// The host programs a release is composed with; none comes from it.
pub(super) struct Tools {
    pub(super) builder: PathBuf,
    /// td-btrfs, which is also mkfs.btrfs.
    pub(super) btrfs: PathBuf,
    /// The td-https that checks an HTTPS enrollment, where there is one.
    pub(super) gateway: Option<PathBuf>,
    pub(super) net: PathBuf,
    /// The checkout's official release root.
    pub(super) root: PathBuf,
}

/// The admitted release. `work` holds its bundle and is removed on drop.
pub(super) struct Fetched {
    pub(super) inputs: ImageInputs,
    pub(super) identity: RunVolume,
    id: String,
    /// The source commit the publisher signed it as.
    pub(super) commit: String,
    pub(super) work: Scratch,
    /// Serializes runs of this profile.
    _lock: File,
}

impl Fetched {
    /// That a composed volume selects the verified deployment.
    pub(super) fn is_deployment(&self, id: &str) -> Result<(), String> {
        if id == self.id {
            return Ok(());
        }
        Err("the composed deployment is not the verified release's".into())
    }
}

fn private_dir(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| failed("create", path, error))
}

/// The root to trust: the one `source` names, or else `official`.
fn root_document(source: &Source, official: &Path) -> Result<String, String> {
    read_root(source.root.as_deref().unwrap_or(official))
}

pub(super) fn read_root(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut text = String::new();
    File::open(path)
        .and_then(|file| file.take(MAX_ROOT_BYTES + 1).read_to_string(&mut text))
        .map_err(|error| failed("read the release root", path, error))?;
    if text.len() as u64 > MAX_ROOT_BYTES {
        return Err(failed("read the release root", path, "it is too large"));
    }
    Ok(text)
}

/// The binary of the checkout crate `name`, built by the host's cargo for
/// this host to run. It enters no build and no image.
fn build_host_crate(repo: &Path, name: &str) -> Result<PathBuf, String> {
    let cargo = crate::check_runner::cargo_on_path(std::env::var_os("PATH").as_deref())
        .ok_or("no cargo on PATH")?;
    build_host_crate_with(&cargo, repo, name)
}

fn build_host_crate_with(cargo: &Path, repo: &Path, name: &str) -> Result<PathBuf, String> {
    let failed = |why: &dyn std::fmt::Display| {
        format_in(
            &Alloc::UNLIMITED,
            format_args!("build {name} with {}: {why}", cargo.display()),
        )
        .unwrap_or_default()
    };
    eprintln!("td-recipe-eval: building {name} for this host");
    let dir = fixture_path(&Alloc::UNLIMITED, repo, name)?;
    let out = Command::new(cargo)
        .args(["build", "--release", "--locked", "--quiet", "--bin", name])
        .args(["--message-format", "json-render-diagnostics"])
        .arg("--manifest-path")
        .arg(fixture_path(&Alloc::UNLIMITED, &dir, "Cargo.toml")?)
        .arg("--target-dir")
        .arg(fixture_path(&Alloc::UNLIMITED, &dir, "target")?)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| failed(&error))?;
    if !out.status.success() {
        return Err(failed(&out.status));
    }
    let built =
        crate::check_runner::cargo_reported_executable(&String::from_utf8_lossy(&out.stdout), name)
            .filter(|path| is_executable(path))
            .ok_or_else(|| failed(&"cargo reported no executable"))?;
    starts_here(&built)
        .map(|()| built)
        .map_err(|error| failed(&error))
}

/// That this host can execute `program`: a `CARGO_BUILD_TARGET` or
/// `build.target` naming another machine builds one it cannot. Run bare it
/// prints its usage and fails, so only starting it is asked for.
fn starts_here(program: &Path) -> std::io::Result<()> {
    Command::new(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

/// The tools, from the checkout `repo` and the host's cargo.
fn host_tools(repo: &Path, account: &ProvisionedAccount) -> Result<Tools, String> {
    let builder = crate::check_runner::find_td_builder_self(repo)?;
    Ok(Tools {
        btrfs: build_host_crate(repo, "td-btrfs")?,
        gateway: if account.serves_https() {
            Some(build_host_crate(repo, "td-https")?)
        } else {
            None
        },
        net: crate::warm::resolve_td_net(&builder)?,
        root: fixture_path(&Alloc::UNLIMITED, repo, ROOT)?,
        builder,
    })
}

/// Where to keep the state of `stem` under the root `trust` in `releases`:
/// the state with the highest floors of those that have trusted `trust`, or
/// this root's own new directory. A state that began at a later root cannot
/// be told from an unrelated one here; `check_floors` finds it.
fn state_base(releases: &Path, stem: &str, trust: &str) -> Result<PathBuf, String> {
    let admission = &Alloc::UNLIMITED;
    let digest = crate::sha256::hex_digest(trust.as_bytes());
    let name = format_in(admission, format_args!("{stem}-{digest}")).map_err(|_| String::new())?;
    let own = fixture_path(admission, releases, &name)?;
    Ok(best_state(releases, stem, trust)?.map_or(own, |(_, base)| base))
}

/// Refuse what the state in `base` admitted if another state has trusted its
/// root and gone further. The fetch may have followed rotations to a root
/// at which that other state began.
fn check_floors(releases: &Path, stem: &str, base: &Path) -> Result<(), String> {
    let admission = &Alloc::UNLIMITED;
    let state = fixture_path(admission, base, "state")?;
    let text = fs::read_to_string(&state).map_err(|error| failed("read", &state, error))?;
    let floors = Floors::parse(&text).ok_or_else(|| failed("read", &state, "it is malformed"))?;
    let version =
        format_in(admission, format_args!("{}", floors.root)).map_err(|_| String::new())?;
    let archive = fixture_path(admission, base, "state.roots")?;
    let root = fixture_path(admission, &archive, &version)?;
    let root = fs::read_to_string(&root).map_err(|error| failed("read", &root, error))?;
    match best_state(releases, stem, &root)? {
        Some((best, other)) if best > floors => Err(failed(
            "the release is older than one seen by",
            &other,
            "refusing it",
        )),
        _ => Ok(()),
    }
}

/// The state of `stem` with the highest floors of those that trust `trust`
/// or have trusted it.
fn best_state(
    releases: &Path,
    stem: &str,
    trust: &str,
) -> Result<Option<(Floors, PathBuf)>, String> {
    let admission = &Alloc::UNLIMITED;
    let entries = match fs::read_dir(releases) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        entries => entries.map_err(|error| failed("read", releases, error))?,
    };
    let mut best: Option<(Floors, PathBuf)> = None;
    for entry in entries {
        let entry = entry.map_err(|error| failed("read", releases, error))?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix(stem)?.strip_prefix('-'))
            .is_some_and(|digest| protocol::valid_digest(digest.as_bytes()));
        if !ours {
            continue;
        }
        let base = entry.path();
        let state = fixture_path(admission, &base, "state")?;
        let text = match fs::read_to_string(&state) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            text => text.map_err(|error| failed("read", &state, error))?,
        };
        // Passing over a state that cannot be read could pass over its floors.
        let floors =
            Floors::parse(&text).ok_or_else(|| failed("read", &state, "it is malformed"))?;
        if trusted(&base, &floors, trust)? && best.as_ref().is_none_or(|(held, _)| floors > *held) {
            best = Some((floors, base));
        }
    }
    Ok(best)
}

/// How far a state has come, compared in this order: counters start again
/// under each root version.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Floors {
    root: u64,
    sequence: u64,
    head: u64,
}

impl Floors {
    /// From td-net's state (net/src/release/format.rs, `State::text`), whose
    /// second line is the current root document in hex.
    fn parse(state: &str) -> Option<Self> {
        let mut lines = state.lines();
        if lines.next() != Some("td-release-state-v1") {
            return None;
        }
        // The version is the root document's second line.
        let mut document = lines.next()?.as_bytes().chunks_exact(2).map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        });
        document.by_ref().find(|byte| *byte == Some(b'\n'))?;
        let mut root = 0u64;
        loop {
            match document.next()?? {
                b'\n' => break,
                digit @ b'0'..=b'9' => {
                    root = root.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
                }
                _ => return None,
            }
        }
        let head = lines.next()?.parse().ok()?;
        lines.next()?;
        let sequence = lines.next()?.parse().ok()?;
        Some(Self {
            root,
            sequence,
            head,
        })
    }
}

/// Whether the state in `base`, at `floors`, trusts or has trusted `root`.
/// td-net archives each root document beside the state, under its version,
/// before trusting it (net/RELEASES.md), so an interrupted rotation leaves
/// one archived that the state has not reached.
fn trusted(base: &Path, floors: &Floors, root: &str) -> Result<bool, String> {
    let admission = &Alloc::UNLIMITED;
    let reached = |version: &&str| {
        version
            .parse::<u64>()
            .is_ok_and(|version| version <= floors.root)
    };
    let Some(version) = root.lines().nth(1).filter(reached) else {
        return Ok(false);
    };
    let archive = fixture_path(admission, base, "state.roots")?;
    let archived = fixture_path(admission, &archive, version)?;
    match fs::read(&archived) {
        Ok(held) => Ok(held == root.as_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(failed("read", &archived, error)),
    }
}

/// Hold what is written into the volume to the release's own files where
/// this checkout's could mislead: a guest refuses a primary name its tables
/// hold, and one without the devbox units ignores the marker.
fn check_against_root(
    account: &ProvisionedAccount,
    passwd: &str,
    group: &str,
    units: &str,
) -> Result<(), String> {
    account.check_tables("the release", passwd, group)?;
    if account.is_devbox() && !units.lines().any(|line| line == DEVBOX_CONDITION) {
        return Err(
            "the release has no devbox support: its services do not read the marker".into(),
        );
    }
    Ok(())
}

/// Warn, without refusing, where the release was built from other source than
/// this checkout, whose account files the volume carries.
pub(super) fn warn_of_other_source(repo: &Path, commit: &str) {
    let git = |arguments: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(arguments)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
    };
    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"]);
    let changes = git(&["status", "--porcelain", "--untracked-files=no"]);
    if let Some(warning) = other_source(commit, head.as_deref(), changes.as_deref()) {
        eprintln!("{warning}");
    }
}

fn other_source(commit: &str, head: Option<&str>, changes: Option<&str>) -> Option<String> {
    let head = head.map_or("an unknown commit", str::trim_end);
    let state = match changes {
        Some("") if head == commit => return None,
        Some("") => "",
        _ => ", with changes",
    };
    format_in(
        &Alloc::UNLIMITED,
        format_args!(
            "   [server-image] WARNING: this checkout is not the release's source. The account and\n            \
             enrollment files on the image follow the checkout; the release may read them\n            \
             differently. If the machine does not admit you, compose from the release's commit.\n            \
             release  {commit}\n            \
             checkout {head}{state}"
        ),
    )
    .ok()
}

/// Build the host tools, then fetch and verify the profile `stem` from
/// `source`. The tools come first: a host that cannot build or run them
/// downloads nothing.
pub(super) fn fetch(
    repo: &Path,
    home: &Path,
    source: &Source,
    stem: &str,
    account: &ProvisionedAccount,
) -> Result<Fetched, String> {
    fetch_with(&host_tools(repo, account)?, home, source, stem, account)
}

/// `dir`, empty and private, removed on drop.
pub(super) fn fresh_work(dir: &Path) -> Result<Scratch, String> {
    let work = Scratch { dir: dir.into() };
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(failed("remove", dir, error));
        }
        _ => {}
    }
    private_dir(dir)?;
    Ok(work)
}

/// Sign `deployment` as `commit` with throwaway keys into a repository in
/// `work`, and fetch it from there. The publisher's own keys sign nothing
/// here. Also answers the bytes fetched: the objects, the index and the head.
pub(super) fn rehearse(
    repo: &Path,
    work: &Path,
    stem: &str,
    commit: &str,
    deployment: &Path,
    account: &ProvisionedAccount,
) -> Result<(Fetched, u64), String> {
    let path = |name: &str| fixture_path(&Alloc::UNLIMITED, work, name);
    let tools = host_tools(repo, account)?;
    let release = |arguments: &[&std::ffi::OsStr]| {
        let out = Command::new(&tools.net)
            .arg("release")
            .args(arguments)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| failed("run", &tools.net, error))?;
        if !out.status.success() {
            return Err(failed("sign the rehearsal with", &tools.net, out.status));
        }
        String::from_utf8(out.stdout).map_err(|error| failed("read", &tools.net, error))
    };
    let (root_key, root_pub) = (path("root.key")?, path("root.pub")?);
    let (key, public) = (path("release.key")?, path("release.pub")?);
    let (root, repository) = (path("root")?, path("repository")?);
    let (root_key, key) = (root_key.as_os_str(), key.as_os_str());
    release(&["keygen".as_ref(), root_key, root_pub.as_ref()])?;
    release(&["keygen".as_ref(), key, public.as_ref()])?;
    let one = "1".as_ref();
    let public = public.as_ref();
    release(&[
        "root".as_ref(),
        one,
        root_key,
        public,
        root_key,
        root.as_ref(),
    ])?;
    let stream = [repository.as_os_str(), root.as_ref(), key, stem.as_ref()];
    let [at, trust, signer, profile] = stream;
    let index = release(&[
        "publish-next".as_ref(),
        at,
        trust,
        signer,
        profile,
        commit.as_ref(),
        deployment.as_ref(),
    ])?;
    let index = index.trim_end();
    // What publishing holds the release key's own index to.
    crate::publish::check_index(&repository, index, stem, commit, deployment)?;
    release(&[
        "promote-next".as_ref(),
        at,
        trust,
        signer,
        profile,
        index.as_ref(),
    ])?;
    let size = |path: &Path| {
        fs::metadata(path)
            .map(|metadata| metadata.len())
            .map_err(|error| failed("inspect", path, error))
    };
    let within = |dir: &str, name: &str| {
        fixture_path(
            &Alloc::UNLIMITED,
            &fixture_path(&Alloc::UNLIMITED, &repository, dir)?,
            name,
        )
    };
    let mut bytes =
        size(&within("heads", stem)?)?.saturating_add(size(&within("releases", index)?)?);
    let objects = fixture_path(&Alloc::UNLIMITED, &repository, "objects")?;
    for object in fs::read_dir(&objects).map_err(|error| failed("read", &objects, error))? {
        let object = object.map_err(|error| failed("read", &objects, error))?;
        bytes = bytes.saturating_add(size(&object.path())?);
    }
    let url = format_in(
        &Alloc::UNLIMITED,
        format_args!("file:{}", repository.display()),
    )
    .map_err(|_| String::new())?;
    let source = Source {
        url: Some(url),
        root: Some(root),
    };
    let fetched = fetch_with(&tools, work, &source, stem, account)?;
    Ok((fetched, bytes))
}

/// Run `command`, passing its errors through as they come. Answers the last
/// line of them if it fails.
fn refusal(mut command: Command) -> std::io::Result<Option<String>> {
    use std::io::BufRead;
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let mut last = String::new();
    if let Some(errors) = child.stderr.take() {
        for line in std::io::BufReader::new(errors).lines() {
            last = line?;
            eprintln!("{last}");
        }
    }
    let status = child.wait()?;
    Ok((!status.success()).then_some(last))
}

/// Hold `stem`'s states in `releases`, from before one is chosen: another
/// run could otherwise advance a second state of the same rotation chain.
fn lock_profile(releases: &Path, stem: &str) -> Result<File, String> {
    let admission = &Alloc::UNLIMITED;
    private_dir(releases)?;
    let name = format_in(admission, format_args!("{stem}.lock")).map_err(|_| String::new())?;
    let path = fixture_path(admission, releases, &name)?;
    let lock = File::create(&path).map_err(|error| failed("open", &path, error))?;
    lock.lock().map_err(|error| failed("lock", &path, error))?;
    Ok(lock)
}

/// `home` holds the replay floors and the object cache, keyed by the profile
/// and the trusted root and not by the URL, so another mirror cannot offer
/// an older release.
pub(super) fn fetch_with(
    tools: &Tools,
    home: &Path,
    source: &Source,
    stem: &str,
    account: &ProvisionedAccount,
) -> Result<Fetched, String> {
    let Tools {
        builder,
        btrfs,
        gateway,
        net,
        root: official,
    } = tools;
    let admission = &Alloc::UNLIMITED;
    let path = |dir: &Path, name: &str| fixture_path(admission, dir, name);
    let trust = root_document(source, official)?;
    account.validate_web(gateway.as_deref())?;
    let releases = path(home, ".td/server-releases")?;
    let lock = lock_profile(&releases, stem)?;
    let base = state_base(&releases, stem, &trust)?;
    private_dir(&base)?;
    let work = fresh_work(&path(&base, "work")?)?;

    let release = |arguments: &[&std::ffi::OsStr]| {
        let mut command = Command::new(net);
        command.arg("release").args(arguments).stdin(Stdio::null());
        command
    };
    let succeeds = |mut command: Command, what: &str| match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(failed(what, net, status)),
        Err(error) => Err(failed(what, net, error)),
    };
    let state = path(&base, "state")?;
    if !state
        .try_exists()
        .map_err(|error| failed("inspect", &state, error))?
    {
        let root = path(&work.dir, "root")?;
        fs::write(&root, &trust).map_err(|error| failed("write", &root, error))?;
        succeeds(
            release(&[
                "init".as_ref(),
                state.as_ref(),
                root.as_ref(),
                stem.as_ref(),
            ]),
            "td-net refused the release root:",
        )?;
    }
    let url = source.url.as_deref().unwrap_or(ENDPOINT);
    println!("   [server-image] fetching the signed {stem} release from {url}");
    let bundle = path(&work.dir, "bundle")?;
    let fetching = release(&[
        "fetch".as_ref(),
        url.as_ref(),
        state.as_ref(),
        path(&base, "cache")?.as_ref(),
        bundle.as_ref(),
    ]);
    if let Some(why) = refusal(fetching).map_err(|error| failed("run", net, error))? {
        return Err(failed("td-net could not fetch the release:", net, why));
    }
    let receipt = release(&["verify".as_ref(), state.as_ref(), bundle.as_ref()])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| failed("run", net, error))?;
    if !receipt.status.success() {
        return Err(failed("td-net refused the release:", net, receipt.status));
    }
    check_floors(&releases, stem, &base)?;
    let receipt = String::from_utf8(receipt.stdout).map_err(|error| failed("read", net, error))?;
    let (commit, id) = receipt
        .trim_end()
        .split_once(' ')
        .ok_or("td-net verified the release without a receipt")?;
    println!("   [server-image] release commit {commit}, deployment {id}");

    // Modes reach the volume verbatim, and the store's are 0444.
    for name in [
        protocol::MANIFEST_NAME,
        "bzImage",
        "initramfs.cpio",
        "root.erofs",
    ] {
        let file = path(&bundle, name)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444))
            .map_err(|error| failed("chmod", &file, error))?;
    }
    let (kernel, _, root) = verify_deployment(&bundle)?;
    let extract = |from: &str, name: &str| {
        let out = path(&work.dir, name)?;
        let mut command = Command::new(builder);
        command.arg("erofs-extract").arg(&root).arg(from).arg(&out);
        succeeds(command, "read the release's root with").map(|()| out)
    };
    let text = |from: &str, name: &str| {
        let out = extract(from, name)?;
        fs::read_to_string(&out).map_err(|error| failed("read the release's", &out, error))
    };
    check_against_root(
        account,
        &text("etc/passwd", "passwd")?,
        &text("etc/group", "group")?,
        &text(UNITS, "units")?,
    )?;
    let selector = extract(protocol::SELECTOR_TEMPLATE_PATH, "stock-selector.cpio")?;
    // td-btrfs is mkfs.btrfs under that name.
    let mkfs = path(&work.dir, "mkfs.btrfs")?;
    symlink(btrfs, &mkfs).map_err(|error| failed("link", &mkfs, error))?;
    Ok(Fetched {
        inputs: ImageInputs {
            kernel,
            selector: VerifiedSelector(selector),
            deployment: bundle,
            mkfs,
            btrfs: btrfs.into(),
            gateway: gateway.as_deref().map(PathBuf::from),
        },
        identity: RunVolume::generate_root_owned(builder.into())?,
        id: id.into(),
        commit: commit.into(),
        work,
        _lock: lock,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    #[ignore = "set TD_TEST_NET to a host td-net binary"]
    fn server_disks_enroll_a_fresh_policy_for_their_own_profile_offline() {
        use std::os::unix::fs::MetadataExt;
        for profile in [
            super::super::server_image::STEM,
            super::super::server_image::FORGE,
        ] {
            let mut account = ProvisionedAccount::rehearsal(profile).unwrap();
            let trust = include_str!("../../../../../../td-update/src/official.root");
            account.publisher = Some(Publisher {
                net: std::env::var_os("TD_TEST_NET").unwrap().into(),
                profile,
                endpoint: "https://publisher.example/td".into(),
                trust: trust.into(),
            });
            let seed = crate::test_temp::TempDir::new("td-server-publisher").unwrap();
            account.stage(seed.path()).unwrap();
            let dir = seed.path().join("@var/lib/td-admin/releases");
            assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(fs::read_to_string(dir.join("root")).unwrap(), trust);
            assert_eq!(
                fs::read_to_string(dir.join("endpoint")).unwrap(),
                "https://publisher.example/td\n"
            );
            let state = fs::read_to_string(dir.join("state")).unwrap();
            assert_eq!(state.lines().last(), Some(profile));
            let floors = Floors::parse(&state).unwrap();
            assert_eq!((floors.head, floors.sequence), (0, 0));
            assert!(trusted(&dir, &floors, trust).unwrap());
            let publisher = account.publisher.as_mut().unwrap();
            assert!(publisher.stage(seed.path()).is_err());
            publisher.trust = "invalid\n".into();
            let seed = crate::test_temp::TempDir::new("td-server-bad-publisher").unwrap();
            assert!(account
                .stage(seed.path())
                .unwrap_err()
                .contains("initialize guest publisher"));
        }
    }

    #[test]
    fn defaults_are_the_repository_and_root_td_admin_trusts() {
        let admin = include_str!("../../../../../../td-update/src/admin.rs");
        assert!(admin.contains(&format!("OFFICIAL_ENDPOINT: &str = \"{ENDPOINT}\";")));
        assert!(admin.contains("OFFICIAL_ROOT: &str = include_str!(\"official.root\");"));
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert_eq!(
            root_document(&Source::default(), &repo.join(ROOT)).unwrap(),
            include_str!("../../../../../../td-update/src/official.root")
        );
    }

    #[test]
    fn a_host_crate_is_the_executable_cargo_reports() {
        let dir = crate::test_temp::TempDir::new("td-host-crate").unwrap();
        let cargo = dir.path().join("cargo");
        let built = dir.path().join("elsewhere");
        fs::write(&built, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&built, fs::Permissions::from_mode(0o755)).unwrap();
        let build = |script: &str| {
            crate::check_runner::write_fake_cargo(&cargo, script);
            build_host_crate_with(&cargo, dir.path(), "tool")
        };
        let report = format!(
            "printf '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"tool\"}},\
             \"executable\":\"{}\"}}\\n'\n",
            built.display()
        );
        assert_eq!(build(&report).unwrap(), built);
        assert!(build(&format!("{report}exit 101\n")).is_err());
        assert!(build("exit 0\n").is_err());
        // Another machine's binary, as a cross `CARGO_BUILD_TARGET` leaves it.
        fs::write(&built, b"\x7fELF\x02\x01\x01").unwrap();
        assert!(build(&report).unwrap_err().contains("build tool with"));
    }

    /// A state directory as td-net leaves it after trusting `roots` in turn.
    fn keep_state(base: &Path, roots: &[&str], head: u64, sequence: u64) {
        let archive = base.join("state.roots");
        fs::create_dir_all(&archive).unwrap();
        for root in roots {
            fs::write(archive.join(root.lines().nth(1).unwrap()), root).unwrap();
        }
        let current = roots.last().unwrap();
        let hex: String = current.bytes().map(|byte| format!("{byte:02x}")).collect();
        let digest = "0".repeat(64);
        let text = format!(
            "td-release-state-v1\n{hex}\n{head}\n{digest}\n{sequence}\n{digest}\n7\nserver\n"
        );
        fs::write(base.join("state"), text).unwrap();
    }

    #[test]
    fn the_state_read_here_is_the_one_td_net_writes() {
        let format = include_str!("../../../../../../net/src/release/format.rs");
        assert!(format.contains(
            "\"td-release-state-v1\\n{}\\n{}\\n{}\\n{}\\n{}\\n{}\\n{}\\n\",\n            \
             sig::to_hex(self.root.text.as_bytes()),\n            self.head_version,\n            \
             self.head_digest,\n            self.sequence,"
        ));
        assert!(format.contains("\"td-release-root-v1\")?;\n        let version = lines.num()?;"));
        let net = include_str!("../../../../../../net/src/release/mod.rs");
        assert!(net.contains("let archive = sidecar(path, \".roots\");"));
        assert!(net.contains("archive.join(state.root.version.to_string());"));
        for bad in [
            "",
            "td-release-state-v1\n",
            "td-release-state-v1\nzz\n1\nd\n1\n",
            "td-release-state-v1\n0a780a\n1\nd\n1\n",
        ] {
            assert_eq!(Floors::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_state_that_trusted_a_root_offers_its_floors() {
        let dir = crate::test_temp::TempDir::new("td-server-release-state").unwrap();
        let releases = dir.path().join("releases");
        let roots: Vec<String> = (2..=4).map(|v| format!("root\n{v}\n")).collect();
        let [two, three, four] = [&*roots[0], &*roots[1], &*roots[2]];
        let own = |root: &str| {
            let digest = crate::sha256::hex_digest(root.as_bytes());
            releases.join(format!("server-{digest}"))
        };
        let base = |stem: &str, root: &str| state_base(&releases, stem, root).unwrap();
        assert_eq!(base("server", three), own(three));

        // A state not yet rotated serves its own root only.
        keep_state(&own(two), &[two], 9, 9);
        assert_eq!(base("server", two), own(two));
        assert_eq!(base("server", three), own(three));
        // One that followed past root 3 to 4 serves every root it trusted.
        keep_state(&own(two), &[two, three, four], 1, 1);
        for root in [two, three, four] {
            assert_eq!(base("server", root), own(two));
        }
        // A later root version outranks any counter under an earlier one,
        keep_state(&own(three), &[three], 9, 9);
        assert_eq!(base("server", three), own(two));
        // and under one root the highest sequence, then head, wins, not the
        // directory named for the root.
        keep_state(&own(three), &[three, four], 1, 2);
        assert_eq!(base("server", three), own(three));
        assert_eq!(base("server", four), own(three));
        keep_state(&own(four), &[four], 5, 1);
        assert_eq!(base("server", four), own(three));
        keep_state(&own(two), &[two, three, four], 2, 2);
        assert_eq!(base("server", four), own(two));

        // An archived root the state has not reached is not yet trusted.
        keep_state(&own(three), &[three, four], 3, 3);
        keep_state(&own(three), &[three], 3, 3);
        fs::remove_dir_all(own(two)).unwrap();
        fs::remove_dir_all(own(four)).unwrap();
        assert!(own(three).join("state.roots/4").exists());
        assert_eq!(base("server", three), own(three));
        assert_eq!(base("server", four), own(four));

        // Another document of the same version, and another profile, do not.
        let other = "another\n3\n";
        assert_eq!(base("server", other), own(other));
        assert!(!base("forge", three).exists());
        // An interrupted first run left no state; a damaged one is not passed over.
        fs::create_dir(own(other)).unwrap();
        assert_eq!(base("server", other), own(other));
        fs::write(own(other).join("state"), "damaged\n").unwrap();
        assert!(state_base(&releases, "server", four).is_err());
    }

    #[test]
    fn a_state_that_began_at_a_later_root_still_refuses_an_older_release() {
        let dir = crate::test_temp::TempDir::new("td-server-release-floors").unwrap();
        let releases = dir.path();
        let (three, four) = ("root\n3\n", "root\n4\n");
        let (old, new) = (
            releases.join(format!("server-{}", "3".repeat(64))),
            releases.join(format!("server-{}", "4".repeat(64))),
        );
        keep_state(&new, &[four], 5, 5);
        // Nothing at root 3 shows that `new` belongs to its chain,
        assert_ne!(state_base(releases, "server", three).unwrap(), new);
        // but once a fetch has followed 3 to 4, its floors count.
        for (sequence, admitted) in [(4, false), (5, true), (6, true)] {
            keep_state(&old, &[three, four], sequence, sequence);
            let result = check_floors(releases, "server", &old);
            assert_eq!(result.is_ok(), admitted, "{result:?}");
        }
        let other = "another\n4\n";
        keep_state(&old, &[other], 1, 1);
        check_floors(releases, "server", &old).unwrap();
    }

    #[test]
    fn a_profile_has_one_lock_whatever_the_root() {
        let dir = crate::test_temp::TempDir::new("td-server-release-lock").unwrap();
        let releases = dir.path().join("releases");
        let held = lock_profile(&releases, "server").unwrap();
        let again = File::open(releases.join("server.lock")).unwrap();
        assert!(again.try_lock().is_err());
        lock_profile(&releases, "forge").unwrap();
        drop(held);
        // Waits, as a test starting a process may hold a copy until its exec.
        again.lock().unwrap();
    }

    #[test]
    fn a_failure_is_reported_by_its_last_line() {
        let sh = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            refusal(command).unwrap()
        };
        assert_eq!(sh("echo progress >&2"), None);
        assert_eq!(sh("echo a >&2; echo b >&2; exit 1").as_deref(), Some("b"));
    }

    #[test]
    fn a_devbox_needs_a_release_that_reads_its_marker() {
        let recipe = include_str!("../../../../recipes/system-x86-64.rs");
        assert!(recipe.contains("condition-path={devbox_marker}\\n"));
        let passwd = "tester::1000:1000:Test User:/home/tester:/bin/sh\n";
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcH";
        let mut account = ProvisionedAccount::new("server-x86-64", "ada", key).unwrap();
        check_against_root(&account, passwd, "", "[rootcheck]\n").unwrap();
        account.enroll_devbox().unwrap();
        let refused = check_against_root(&account, passwd, "", "[rootcheck]\n").unwrap_err();
        assert!(refused.contains("no devbox support"), "{refused}");
        let units = format!("[devbox-keys]\n{DEVBOX_CONDITION}\n");
        check_against_root(&account, passwd, "", &units).unwrap();
        assert!(check_against_root(&account, passwd, "ada:x:9:\n", &units).is_err());
    }

    #[test]
    fn only_a_clean_checkout_of_the_release_commit_is_not_warned_of() {
        assert_eq!(other_source("a1", Some("a1\n"), Some("")), None);
        for (head, changes) in [
            (Some("b2\n"), Some("")),
            (Some("a1\n"), Some(" M x\n")),
            (Some("a1\n"), None),
            (None, None),
        ] {
            let warning = other_source("a1", head, changes).unwrap();
            assert!(warning.contains("WARNING"), "{warning}");
        }
    }

    #[test]
    fn a_named_root_is_read_whole_or_refused() {
        let dir = crate::test_temp::TempDir::new("td-server-release-root").unwrap();
        let root = dir.path().join("root");
        let official = dir.path().join("official");
        fs::write(&official, "another\n").unwrap();
        let source = Source {
            url: None,
            root: Some(root.clone()),
        };
        assert!(root_document(&source, &official).is_err());
        fs::write(&root, "a root\n").unwrap();
        assert_eq!(root_document(&source, &official).unwrap(), "a root\n");
        fs::write(&root, vec![b'x'; MAX_ROOT_BYTES as usize + 1]).unwrap();
        assert!(root_document(&source, &official).is_err());
    }
}
