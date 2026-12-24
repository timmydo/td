//! Trusted, local preparation. Only immutable inputs and the main mirror enter the profile.
use super::*;
use std::process::{Command, Stdio};

fn run(cmd: &mut Command, error: &'static str) -> io::Result<()> {
    if cmd.stdin(Stdio::null()).status()?.success() {
        Ok(())
    } else {
        Err(io::Error::other(error))
    }
}

fn line(command: &mut Command, slot: &mut [u8; 1025]) -> io::Result<usize> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let read = (|| {
        let mut pipe = child.stdout.take().ok_or_else(invalid)?;
        let mut n = 0;
        while n < slot.len() {
            let len = match pipe.read(slot.get_mut(n..).ok_or_else(invalid)?) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if len == 0 {
                return Ok(n);
            }
            n += len;
        }
        Err(invalid())
    })();
    if read.is_err() {
        let _ = child.kill();
    }
    if !child.wait()?.success() {
        return Err(invalid());
    }
    read
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env_clear()
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args(["-c", "core.hooksPath=/dev/null"]);
    for name in ["PATH", "HOME", "SSH_AUTH_SOCK"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd
}

fn clean(root: &Path) -> io::Result<()> {
    let mut buf = [0; 1025];
    if line(git(root).args(["rev-parse", "--show-prefix"]), &mut buf)? != 1
        || buf.first() != Some(&b'\n')
    {
        return Err(io::Error::other("use the checkout root"));
    }
    let status = line(
        git(root).args(["status", "--porcelain", "--untracked-files=normal"]),
        &mut buf,
    );
    if !matches!(status, Ok(0)) {
        return Err(io::Error::other("use a clean trusted checkout"));
    }
    Ok(())
}

fn absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(io::Error::other("worker input already exists")),
    }
}

// A warm can replace an old vendor directory. A snapshot copy preserves
// links, which could leave the offline job dependent on host paths.
fn check_native_layout(root: &Path) -> io::Result<()> {
    fn present(path: &Path) -> io::Result<bool> {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => Ok(true),
            Ok(_) => Err(io::Error::other("expected a real Cargo vendor directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    let mut cache_buf = [0; 4096];
    let cache = ready::child_path(root, ".td-build-cache/crate-vendor", &mut cache_buf)?;
    if present(cache)? {
        for name in ["td-net", "td-crypto"] {
            let mut set_buf = [0; 4096];
            let set = ready::child_path(cache, name, &mut set_buf)?;
            let mut vendor_buf = [0; 4096];
            let vendor = ready::child_path(set, "vendor", &mut vendor_buf)?;
            if present(set)? && present(vendor)? {
                for entry in fs::read_dir(vendor)? {
                    if !entry?.file_type()?.is_file() {
                        return Err(io::Error::other("expected regular Cargo vendor files"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn resolved(path: &Path) -> io::Result<std::path::PathBuf> {
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(invalid());
    }
    for parent in path.ancestors() {
        match parent.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => {
                result?;
            }
        }
        let base = fs::canonicalize(parent)?;
        let rest = path.strip_prefix(parent).map_err(|_| invalid())?;
        let mut buf = [0; 4096];
        let name = format_into(
            &mut buf,
            format_args!(
                "{}/{}",
                base.to_str().ok_or_else(invalid)?,
                rest.to_str().ok_or_else(invalid)?
            ),
        )
        .map_err(|_| invalid())?;
        let alloc = td_alloc::Alloc::UNLIMITED;
        return Ok(td_alloc::string_in(&alloc, name)
            .map_err(|_| io::ErrorKind::OutOfMemory)?
            .into());
    }
    Err(invalid())
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    absent(to)?;
    if !from.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    run(
        Command::new("cp")
            .args(["-a", "--reflink=auto", "--"])
            .arg(from)
            .arg(to),
        "copying worker cache",
    )
}

pub(super) struct Plan<'a> {
    slots: &'a str,
    suite: &'a str,
    root: &'a Path,
    origin: &'a str,
    dest: &'a Path,
    transport: &'a str,
    kit: Option<&'a str>,
    memory: Option<u32>,
}

/// A setup profile has one private input tree and no external build cache.
/// Its transport stays entirely on the worker side of the UI boundary.
pub(super) struct Saved<'a> {
    pub token: Id,
    pub suite: Id,
    slots: &'a str,
    dest: &'a Path,
    transport: &'a str,
    guest: Guest<'a>,
}

type Guest<'a> = Option<(&'a str, Option<&'a str>)>;

/// The kit and any guest memory a KVM profile names.
fn split_kit(head: &str) -> Option<(&str, Guest<'_>)> {
    let Some((prefix, guest)) = head.split_once("\n--kvm\n") else {
        return Some((head, None));
    };
    let (kit, memory) = match guest.split_once("\n--vm-memory-mib\n") {
        Some((kit, mib)) => (kit, Some(mib)),
        None => (guest, None),
    };
    (Path::new(kit).is_absolute()
        && kit.len() <= 1024
        && !kit.contains(['\r', '\n', '\0'])
        && memory.is_none_or(|mib| {
            (1..=10).contains(&mib.len()) && mib.bytes().all(|b| b.is_ascii_digit())
        }))
    .then_some((prefix, Some((kit, memory))))
}

pub(super) fn saved(data: &[u8]) -> Option<Saved<'_>> {
    let text = std::str::from_utf8(data).ok()?;
    let (head, transport) = text.split_once("\n--connect\n")?;
    let (head, guest) = split_kit(head)?;
    let mut lines = head.lines();
    let slots = lines.next()?;
    slot_number(slots).ok()?;
    let suite = Id::Sha256(checks::digest(lines.next()?).ok()?);
    let tool = lines.next()?;
    let prefix = tool
        .strip_suffix("/checker")
        .or_else(|| tool.strip_suffix("/td-builder"))?;
    let dest = Path::new(prefix.strip_suffix("/inputs")?);
    if !dest.is_absolute() || transport.is_empty() || text.contains(['\0', '\r']) {
        return None;
    }
    for part in ["/main.git/objects", "/sources", "", "/scratch", "/reports"] {
        let value = lines.next()?;
        if !part.is_empty() && value.strip_prefix(prefix) != Some(part) {
            return None;
        }
    }
    lines.next().is_none().then(|| Saved {
        token: Id::Sha256(Sha256::digest(data)),
        suite,
        slots,
        dest,
        guest,
        transport,
    })
}

pub(super) fn refresh<'a>(
    data: &'a [u8],
    prior: &'a [u8],
    home: &Path,
) -> Result<Plan<'a>, Failure> {
    let old = saved(prior).ok_or_else(invalid)?;
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    let (token, rest) = text.split_once('\n').ok_or(Failure::Usage)?;
    if Id::Sha256(checks::digest(token)?) != old.token {
        return Err(io::Error::other("saved profile changed").into());
    }
    let next = validated(old.slots, rest, old.transport, old.guest)?;
    let mut buf = [0; 4096];
    let mut child = |root: &Path, part: &str| resolved(ready::child_path(root, part, &mut buf)?);
    let writes = [
        resolved(next.dest)?,
        fs::canonicalize(next.root)?,
        child(next.root, "target")?,
        child(next.root, "target/release")?,
        child(next.root, ".td-build-cache")?,
        child(next.root, ".td-build-cache/crate-vendor")?,
        child(home, ".td/sources")?,
    ];
    // The input tree or one of its working directories may have moved
    // independently of the profile's top-level directory.
    for part in [
        "",
        "inputs",
        "inputs/main.git",
        "inputs/main.git/objects",
        "inputs/sources",
        "inputs/sources/crate-vendor",
        "inputs/checker",
        "inputs/scratch",
        "inputs/reports",
    ] {
        let previous = if part.is_empty() {
            resolved(old.dest)?
        } else {
            child(old.dest, part)?
        };
        if writes
            .iter()
            .any(|path| path.starts_with(&previous) || previous.starts_with(path))
        {
            return Err(io::Error::other("keep the previous cache separate").into());
        }
    }
    absent(next.dest)?;
    Ok(next)
}

pub(super) fn plan(data: &[u8]) -> Result<Plan<'_>, Failure> {
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    let (head, transport) = text.split_once("\n--connect\n").ok_or(Failure::Usage)?;
    let (head, guest) = split_kit(head).ok_or(Failure::Usage)?;
    let (slots, rest) = head.split_once('\n').ok_or(Failure::Usage)?;
    validated(slots, rest, transport, guest)
}

fn validated<'a>(
    slots: &'a str,
    rest: &'a str,
    transport: &'a str,
    guest: Guest<'a>,
) -> Result<Plan<'a>, Failure> {
    let mut fields = rest.lines();
    let (Some(suite), Some(root), Some(origin), Some(dest), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let count = slot_number(slots)?;
    checks::digest(suite)?;
    let (root, dest) = (Path::new(root), Path::new(dest));
    if !root.is_absolute()
        || !dest.is_absolute()
        || origin.starts_with('-')
        || !(origin.starts_with('/')
            || origin.split_once(':').is_some_and(|(host, rest)| {
                !host.is_empty() && !host.contains('/') && !rest.is_empty()
            }))
        || dest.starts_with("/tmp")
    {
        return Err(Failure::Usage);
    }
    if transport.lines().count() > 32 {
        return Err(Failure::Usage);
    }
    let program = transport.lines().next().ok_or(Failure::Usage)?;
    if !Path::new(program).is_absolute() {
        return Err(Failure::Usage);
    }
    executable(Path::new(program))?;
    let kit = guest.map(|(kit, _)| kit);
    // Size the guest before preparing: a host that cannot hold every
    // slot's guest is refused, and the enrollment keeps the size.
    let memory = match guest {
        Some((kit, memory)) => Some(ready::guest_size(Path::new(kit), count, memory)?.memory_mib),
        None => None,
    };
    Ok(Plan {
        slots,
        suite,
        root,
        origin,
        dest,
        kit,
        memory,
        transport,
    })
}

pub(super) fn prepare(home: &Path, plan: Plan<'_>, out: &mut [u8; MAX]) -> Result<usize, Failure> {
    let Plan {
        slots,
        suite,
        root,
        origin,
        dest,
        kit,
        memory,
        transport,
    } = plan;
    let target = resolved(dest)?;
    let mut buf = [0; 4096];
    let sources = ready::child_path(home, ".td/sources", &mut buf)?;
    if target.starts_with("/tmp")
        || target.as_os_str().len() > 970
        || arg(target.as_os_str())?.contains([':', '\r', '\n'])
        || dest.as_os_str().len() > 970
    {
        return Err(Failure::Usage);
    }
    for avoid in [
        fs::canonicalize(root)?,
        resolved(sources)?,
        fs::canonicalize(".")?,
    ] {
        if target.starts_with(&avoid) || avoid.starts_with(&target) {
            return Err(Failure::Usage);
        }
    }
    clean(root)?;
    check_native_layout(root)?;
    td_fs::private_dir(dest)?;
    let guard = directory(dest)?;
    if !lock(&guard)? {
        return Err(io::Error::other("worker inputs busy").into());
    }
    let mut name = [0; 4096];
    let inputs = ready::child_path(dest, "inputs", &mut name)?;
    absent(inputs)?;
    if fs::canonicalize(dest)? != target {
        return Err(Failure::Usage);
    }
    let temp = td_fs::TempDir::new_in(dest, "prepare")?;
    let stage = temp.path();
    let mut tools = [0; 1025];
    let n = line(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .current_dir(root),
        &mut tools,
    )?;
    let sysroot = std::str::from_utf8(tools.get(..n).ok_or_else(invalid)?)
        .map_err(|_| invalid())?
        .trim_end();
    if sysroot.len() > 1024 || !Path::new(sysroot).is_absolute() || sysroot.contains(['\r', '\n']) {
        return Err(invalid().into());
    }
    let mut rust_path = [0; 4096];
    let rustc = ready::child_path(Path::new(sysroot), "bin/rustc", &mut rust_path)?;
    let mut cargo_path = [0; 4096];
    let cargo = ready::child_path(Path::new(sysroot), "bin/cargo", &mut cargo_path)?;
    executable(rustc)?;
    executable(cargo)?;
    let profile = |dir: &Path, out: &mut [u8; MAX]| -> Result<usize, Failure> {
        let mut tail = &mut out[..];
        let prefix = arg(dir.as_os_str())?;
        writeln!(
            tail,
            "{slots}\n{suite}\n{prefix}/checker\n{prefix}/main.git/objects"
        )?;
        writeln!(
            tail,
            "{prefix}/sources\n{sysroot}\n{prefix}/scratch\n{prefix}/reports"
        )?;
        if let Some(path) = kit {
            writeln!(tail, "--kvm\n{path}")?;
            if let Some(mib) = memory {
                writeln!(tail, "--vm-memory-mib\n{mib}")?;
            }
        }
        writeln!(tail, "--connect")?;
        for word in transport.lines() {
            writeln!(tail, "{word}")?;
        }
        Ok(MAX - tail.len())
    };
    profile(inputs, out)?;
    run(
        git(stage).args([
            "clone",
            "--bare",
            "--no-local",
            "--single-branch",
            "--branch",
            "main",
            "--no-tags",
            "--",
            origin,
            "main.git",
        ]),
        "cloning trusted main",
    )?;
    run(
        Command::new(cargo)
            .env("RUSTC", rustc)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .current_dir(root)
            .env_remove("CARGO_BUILD_TARGET")
            .args([
                "build",
                "--release",
                "--locked",
                "--offline",
                "--target-dir",
                "target",
                "--manifest-path",
                "builder/Cargo.toml",
                "--package",
                "td-builder",
                "--package",
                "td-recipe",
            ]),
        "building trusted host tools",
    )?;
    let mut builder_path = [0; 4096];
    let builder = ready::child_path(root, "target/release/td-builder", &mut builder_path)?;
    for target in ["system-x86-64", "forge-server-x86-64"] {
        run(
            Command::new(ready::child_path(
                root,
                "target/release/td-recipe-eval",
                &mut [0; 4096],
            )?)
            .current_dir(root)
            .env("TD_BUILDER_SELF", builder)
            .args(["warm", target]),
            "warming pinned inputs",
        )?;
    }
    run(
        Command::new(builder)
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("TD_ROOT")
            .env("TD_BUILDER_SELF", builder)
            .args(["gate-crates", "warm-native"]),
        "preparing native Cargo sources",
    )?;
    clean(root)?;
    check_native_layout(root)?;
    let mut a = [0; 4096];
    let mut b = [0; 4096];
    copy(sources, ready::child_path(stage, "sources", &mut b)?)?;
    fs::set_permissions(
        ready::child_path(stage, "sources", &mut b)?,
        fs::Permissions::from_mode(0o700),
    )?;
    copy(
        ready::child_path(root, ".td-build-cache/crate-vendor", &mut a)?,
        ready::child_path(stage, "sources/crate-vendor", &mut b)?,
    )?;
    for name in ["checker", "scratch", "reports"] {
        td_fs::private_dir(ready::child_path(stage, name, &mut a)?)?;
    }
    let n = profile(stage, out)?;
    work(out.get(..n).ok_or_else(invalid)?, Mode::Validate)?;
    let size = profile(inputs, out)?;
    fs::rename(stage, inputs)?;
    guard.sync_all()?;
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_keeps_the_vm_and_transport() {
        let data=format!("1\n{}\n/w/inputs/checker\n/w/inputs/main.git/objects\n/w/inputs/sources\n/tools\n/w/inputs/scratch\n/w/inputs/reports\n--kvm\n/kit\n--connect\n/bin/ssh\nworker\n","a".repeat(64));
        assert!(saved(data.as_bytes()).is_some_and(
            |p| p.guest == Some(("/kit", None)) && p.transport == "/bin/ssh\nworker\n"
        ));
        let fixed = data.replace("/checker", "/td-builder");
        assert!(saved(fixed.as_bytes()).is_some());
        let sized = data.replace("/kit\n", "/kit\n--vm-memory-mib\n12288\n");
        assert!(saved(sized.as_bytes()).is_some_and(|p| p.guest == Some(("/kit", Some("12288")))));
        for bad in [
            "relative",
            "",
            "/kit\nextra",
            "/kit\n--kvm\n/other",
            "/kit\n--vm-memory-mib\n12G",
            "/kit\n--vm-memory-mib\n1\n2",
            "relative\n--vm-memory-mib\n8192",
        ] {
            assert!(saved(data.replace("/kit", bad).as_bytes()).is_none());
        }
    }
}
