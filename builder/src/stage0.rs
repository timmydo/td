//! stage0 — the guix-free stage0 td-builder provisioning chain, in Rust
//! (re #469: the check/setup path must run NO ambient host shell).
//!
//! This absorbs the retired shell chain tests/stage0-builder.sh →
//! tools/bootstrap-td-builder.sh → tools/provision-{rust,cc}.sh into
//! td-builder itself, verbs `stage0-place` / `provision-rust` /
//! `provision-cc`. Same contract, no `sh`:
//!
//! The standard td system (`ID=td` in `/etc/os-release`) uses its installed
//! Rust toolchain, linked through td-link, instead. It never installs a musl target
//! or replacement Rust toolchain. Both configurations produce statically linked
//! helpers checked with `assert_static`; selecting the native configuration
//! grants no target-artifact provenance. The musl details below describe other
//! hosts. See td-vm/DESIGN.md for the native development contract.
//! A td system with a `/usr` provisions nothing: td has none, so it is a
//! Flathub runtime a workspace named ([`HostFacts::runtime_refusal`]).
//!
//! - `provision_rust` / `provision_cc` — resolve the SEED build's toolchain
//!   guix-free and return a PATH fragment (colon-joined bin dirs). Resolution
//!   order (first hit wins; DESIGN §Provenance head; human 2026-07-01 "we can
//!   expect the user to provide it, otherwise use rustup in the scripts to
//!   fetch"):
//!     1. TD_RUST_HOME / TD_CC_HOME — an explicitly PROVIDED toolchain; a
//!        provided-but-unusable home is an ERROR, not a fallthrough.
//!     2. rustc+cargo / the system cc already on PATH — the primary guix-free
//!        resolution (rustup's default, a distro package, or a guix-home
//!        profile): whatever the host provides, no /gnu/store pin.
//!     3. rustup (`TD_RUST_VERSION`, default 1.101.0) — installs the pinned
//!        toolchain AND `rustup target add x86_64-unknown-linux-musl`.
//!
//!   The resolved rust MUST ship the [`MUSL_TARGET`] self-contained static std
//!   (`ensure_musl_target`) — the source of the `+crt-static` libc.a that
//!   replaced the retired guix glibc:static pin. NEVER guix/guile. An ABSENT
//!   toolchain ([`ProvisionErr::Unavailable`]) is `EXIT_UNPROVISIONED` (69) at
//!   the verb. A broken toolchain exits 1. Both fail checks.
//!
//! - `bootstrap_stage0` — cargo-compile td-builder from builder/ source for
//!   [`MUSL_TARGET`] under a CLEARED environment (only the provisioned toolchain
//!   on PATH — the `env -i` of the old script), offline + frozen. The build is
//!   fully STATIC (musl's self-contained libc.a linked by the bundled `rust-lld`)
//!   so the placed builder has an EMPTY runtime-LINK closure (no PT_INTERP, no
//!   DT_NEEDED): the sandbox stages NO host `lib/` for it, so no host library —
//!   or a stray +x libtool archive beside one — leaks in (re #469). Asserted
//!   static AND smoke-run (a broken/absent musl std links nothing) before use.
//!
//! - `stage0_place` — the ONE entry point every stage0 consumer goes through
//!   (the gate bodies' PlacedStage0, the check prelude, td-recipe-eval's
//!   check-runner, gate 171): memoized on a fingerprint of the builder
//!   source (BASEDIR/.stage0-meta records fingerprint + placed path), locked
//!   against concurrent placers sharing BASEDIR, and the stage0 places ITSELF
//!   via its own `store-add-builder` — no guix-built td-builder anywhere.
//!   Stale placements from earlier fingerprints are swept (#309).

mod shared;
use shared::{Slot, Tool};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The resolver's inputs, read from the environment ONCE at the entry point
/// (`from_env`) and passed down — so the resolution logic itself is a pure
/// function of this struct and unit tests need no env-var mutation.
pub(crate) struct ProvisionEnv {
    /// TD_RUST_HOME — an explicitly provided Rust toolchain root.
    pub(crate) rust_home: Option<String>,
    /// TD_CC_HOME — an explicitly provided C toolchain root.
    pub(crate) cc_home: Option<String>,
    /// TD_RUST_VERSION — the rustup toolchain to install on a host without rust
    /// on PATH.
    pub(crate) rust_version: String,
    /// The PATH searched for rustc/cargo/rustup and the system cc.
    pub(crate) search_path: String,
    /// The standard td system uses its installed toolchain.
    pub(crate) native_td: bool,
    /// The host has a `/usr`: on td, a Flathub runtime's ([`HostFacts`]).
    pub(crate) has_usr: bool,
    /// TD_STAGE0_TARGET_DIR — where the updater just built this checkout's
    /// builder ([`update_target`]).
    pub(crate) stage0_target: Option<String>,
}

impl ProvisionEnv {
    pub(crate) fn from_env(_root: &Path) -> Self {
        // `${VAR:-default}` semantics: an EMPTY env var falls through like an
        // unset one (the old scripts' `[ -n "${TD_RUST_HOME:-}" ]`).
        let nonempty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let host = HostFacts::read();
        ProvisionEnv {
            rust_home: nonempty("TD_RUST_HOME"),
            cc_home: nonempty("TD_CC_HOME"),
            rust_version: nonempty("TD_RUST_VERSION").unwrap_or_else(|| "1.101.0".to_string()),
            search_path: std::env::var("PATH").unwrap_or_default(),
            native_td: host.native_td,
            has_usr: host.has_usr,
            stage0_target: nonempty(td_engine::native_cache::STAGE0_TARGET_ENV),
        }
    }

    fn host(&self) -> HostFacts {
        HostFacts {
            native_td: self.native_td,
            has_usr: self.has_usr,
        }
    }
}

/// The two facts about the host that its trust zone turns on, read from the
/// real root alone ([`HostFacts::read`]): no variable or argument names
/// another root. That td has no `/usr` is pinned in the image: the system
/// recipe's `the_root_has_no_usr`, its shape check over the composed root
/// and every boot's rootcheck. That a runtime workspace keeps td's
/// os-release is pinned in td-jail (`a_runtime_workspace_keeps_the_hosts_os_release`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostFacts {
    /// `/etc/os-release` says td ([`is_td_system`]). A missing, unreadable
    /// or other os-release says not, so another host is never refused.
    pub(crate) native_td: bool,
    /// `/usr` is there, as anything: its lstat succeeds, or fails other than
    /// as not found, so on td a doubt about it refuses.
    pub(crate) has_usr: bool,
}

impl HostFacts {
    pub(crate) fn read() -> Self {
        Self::under(Path::new("/"))
    }

    fn under(root: &Path) -> Self {
        HostFacts {
            native_td: std::fs::read_to_string(root.join("etc/os-release"))
                .is_ok_and(|text| is_td_system(&text)),
            has_usr: std::fs::symlink_metadata(root.join("usr")).map_or_else(
                |error| error.kind() != std::io::ErrorKind::NotFound,
                |_| true,
            ),
        }
    }

    /// Why td's control plane may not be built, checked or run here: td has
    /// no `/usr`, so on td one is a Flathub runtime a workspace named
    /// (applications/jail.md), whose `gcc` and `ar` follow td's `/bin` on
    /// `PATH` and from which td's glibc loads. None elsewhere.
    pub(crate) fn runtime_refusal(self) -> Option<String> {
        (self.native_td && self.has_usr).then(|| {
            "this td system has a /usr, which on td only a Flathub runtime a workspace \
             names puts there; td's control plane is not built, checked or run with its \
             tools (AGENTS.md, \"Trust zones\")"
                .to_string()
        })
    }
}

/// Every provisioning path starts here: a runtime's `/usr` supplies no tool.
fn refuse_runtime_host(env: &ProvisionEnv) -> Result<(), ProvisionErr> {
    match env.host().runtime_refusal() {
        Some(why) => Err(ProvisionErr::Broken(why)),
        None => Ok(()),
    }
}

// This selects a compiler configuration, never artifact provenance or authority.
fn is_td_system(text: &str) -> bool {
    let mut ids = text.lines().filter_map(|line| line.strip_prefix("ID="));
    matches!(ids.next(), Some("td" | "\"td\"" | "'td'")) && ids.next().is_none()
}

fn native_std_in(toolchain: &Toolchain) -> Result<(), ProvisionErr> {
    let rustc = Path::new(&toolchain.bin).join("rustc");
    let host = rustc_host_triple(&rustc).map_err(ProvisionErr::Broken)?;
    if host != GNU_TARGET {
        return Err(ProvisionErr::Broken(format!(
            "td's native control-plane build requires {GNU_TARGET}, found {host}"
        )));
    }
    let lib = Path::new(&toolchain.sysroot)
        .join("lib/rustlib")
        .join(GNU_TARGET)
        .join("lib");
    let entries = std::fs::read_dir(&lib)
        .map_err(|error| ProvisionErr::Broken(format!("read {}: {error}", lib.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| ProvisionErr::Broken(error.to_string()))?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("libstd-") && name.ends_with(".rlib"))
            && entry.path().is_file()
        {
            return Ok(());
        }
    }
    Err(ProvisionErr::Broken(format!(
        "no native Rust standard library in {}",
        lib.display()
    )))
}

pub(crate) fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Colon-join two bin dirs, de-duplicated when they are the same directory.
fn emit_frag(a: &str, b: &str) -> String {
    if a == b {
        a.to_string()
    } else {
        format!("{a}:{b}")
    }
}

fn rustc_sysroot(rustc: &Path) -> Result<String, String> {
    let out = Command::new(rustc)
        .arg("--print")
        .arg("sysroot")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn {}: {e}", rustc.display()))?;
    if !out.status.success() {
        return Err(format!(
            "`rustc --print sysroot` failed for {}",
            rustc.display()
        ));
    }
    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // A wrapper rustc that exits 0 without handling `--print sysroot` answers with
    // nothing, and `Path::new("").join("bin")` is the RELATIVE path `bin`. That would
    // both choose a PATH fragment and decide whether the musl std is missing — the
    // second of which spends a network fetch and mutates the host — off a directory
    // this process happens to be standing in.
    if !Path::new(&sysroot).is_absolute() {
        return Err(format!(
            "`rustc --print sysroot` from {} answered {sysroot:?}, which is not an absolute path",
            rustc.display()
        ));
    }
    Ok(sysroot)
}

/// A resolved toolchain: the bin dir to put on the cleared-env PATH, and the sysroot
/// its rustc reported. The two travel together because asking twice is both a second
/// subprocess and an unchecked assumption that the two answers agree.
struct Toolchain {
    bin: String,
    sysroot: String,
}

/// The toolchain `rustc` belongs to. A `rustc` is usually a rustup SHIM
/// (`~/.cargo/bin/rustc`) that re-enters rustup to pick a toolchain, and
/// [`bootstrap_stage0`] runs cargo under a CLEARED environment with `HOME` pointed at
/// its own scratch — where the shim finds neither a `RUSTUP_HOME` nor a default and
/// exits before cargo starts. So `bin` is the SYSROOT's bin dir whenever that holds a
/// complete rustc+cargo, which is what turns a shim into the toolchain it stands for.
/// A sysroot with no such dir falls back to where `rustc` was found, which is what
/// keeps guix and nix (cargo in a separate output) on their own layout. It is not
/// shim-specific: any rustc whose sysroot bin holds both binaries is followed there,
/// so a flag-injecting wrapper is bypassed in favour of what it wraps. Shims are a
/// property of the BINARIES,
/// not of how they were found, so `TD_RUST_HOME` goes through this too — pointing it
/// at `~/.cargo` is a plausible reading of "the rust home" and used to fail exactly
/// like the PATH case, deep in the build.
fn toolchain_at(rustc: &Path) -> Result<Toolchain, String> {
    let sysroot = rustc_sysroot(rustc)?;
    let sysbin = Path::new(&sysroot).join("bin");
    let bin = if is_exec(&sysbin.join("rustc")) && is_exec(&sysbin.join("cargo")) {
        sysbin.to_string_lossy().into_owned()
    } else {
        rustc
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    Ok(Toolchain { bin, sysroot })
}

/// Add [`MUSL_TARGET`] to the toolchain `rust_bin_dir` came from, when rustup owns
/// it. Resolution path 3 already does this for a toolchain rustup INSTALLS; a host
/// that brought its own rustup toolchain takes path 2 instead and used to get a hard
/// error telling it to run this very command by hand. `rustup which rustc` names the
/// ACTIVE toolchain's rustc: only when that is the toolchain we resolved may we add
/// to it, otherwise the target lands somewhere this build never looks. The add itself
/// takes no `--toolchain` (unlike path 3, which names the one it just installed), so
/// what closes the gap between the two calls is the caller re-checking the sysroot
/// afterwards — an add that landed elsewhere leaves the std still missing and reds.
///
/// This fetches over the network and mutates the host toolchain. `TD_RUST_HOME` is the
/// way to decline: it resolves at path 1, which never reaches rustup.
fn rustup_add_musl_target(search_path: &str, rust_bin_dir: &str) -> Result<(), String> {
    let rustup =
        find_in_path(search_path, "rustup").ok_or_else(|| "no rustup on PATH".to_string())?;
    let which = Command::new(&rustup)
        .args(["which", "rustc"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn {}: {e}", rustup.display()))?;
    if !which.status.success() {
        // Path 3 forwards on the identical call: WHY rustup refused is the entire
        // content of this failure, and capturing it drops it.
        forward_to_stderr(&which);
        return Err("`rustup which rustc` failed".to_string());
    }
    // Compare the two rustc paths RESOLVED, never lexically: rustup answers out of
    // `$HOME` while the sysroot answer comes from rustc itself, and this very host
    // reaches one toolchain as both /home/timmy/.rustup/… and
    // /var/home/timmy/.rustup/… because /home is a symlink. A lexical compare
    // refuses the add on exactly the stock rustup host it exists for.
    // A path that will not canonicalize is `None`, and two `None`s must not read as
    // agreement, so an unresolvable side refuses.
    let active = PathBuf::from(String::from_utf8_lossy(&which.stdout).trim());
    let resolved = Path::new(rust_bin_dir).join("rustc");
    let same = match (active.canonicalize(), resolved.canonicalize()) {
        (Ok(a), Ok(r)) => a == r,
        _ => false,
    };
    if !same {
        return Err(format!(
            "rustup's active rustc ({}) is not the resolved toolchain ({})",
            active.display(),
            resolved.display()
        ));
    }
    eprintln!("td-builder: adding the {MUSL_TARGET} target to rustup's active toolchain");
    let add = Command::new(&rustup)
        .args(["target", "add", MUSL_TARGET])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn {}: {e}", rustup.display()))?;
    forward_to_stderr(&add);
    if !add.status.success() {
        return Err(format!("`rustup target add {MUSL_TARGET}` failed"));
    }
    Ok(())
}

/// Why the musl check said no, split by whether an ABSENCE was actually diagnosed.
/// Only `Missing` may be answered with a host-mutating `rustup target add`; anything
/// else would install a target nobody established was missing.
enum MuslErr {
    /// The self-contained `libc.a` is not there.
    Missing(String),
    /// The question could not be answered: rustc would not report a sysroot, or the
    /// `libc.a` could not be stat'd (permissions, I/O, a symlink loop), or something
    /// that is not a file sits at its path.
    Undiagnosed(String),
}

impl MuslErr {
    fn into_message(self) -> String {
        match self {
            MuslErr::Missing(m) | MuslErr::Undiagnosed(m) => m,
        }
    }
}

/// The provisioned rust MUST ship [`MUSL_TARGET`]'s self-contained static std
/// (`rust-std-x86_64-unknown-linux-musl`) — the source of the `+crt-static`
/// `libc.a` that replaced the guix glibc:static pin. Verify it once, up front,
/// with a clear message rather than a cryptic link failure deep in the build.
fn musl_std_in(sysroot: &str) -> Result<(), MuslErr> {
    let libc_a = Path::new(sysroot)
        .join("lib/rustlib")
        .join(MUSL_TARGET)
        .join("lib/self-contained/libc.a");
    // Only a NotFound is an absence. A permission error, an I/O error or a symlink
    // loop all leave the question open, and answering them by installing the target
    // is a host mutation on top of a fault nobody diagnosed.
    match std::fs::metadata(&libc_a) {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => Err(MuslErr::Undiagnosed(format!(
            "{} exists but is not a file; the toolchain's musl rust-std is unusable",
            libc_a.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MuslErr::Missing(format!(
            "the provisioned rust toolchain lacks the {MUSL_TARGET} static std (missing {}) — \
             add it with `rustup target add {MUSL_TARGET}` or provide a TD_RUST_HOME whose \
             rust-std ships the self-contained musl libc.a",
            libc_a.display()
        ))),
        Err(e) => Err(MuslErr::Undiagnosed(format!(
            "stat {}: {e}",
            libc_a.display()
        ))),
    }
}

/// `musl_std_in` for a caller holding a bin dir rather than a sysroot (resolution
/// path 3, whose toolchain rustup just named): ask rustc, then check.
fn ensure_musl_target(rust_bin_dir: &str) -> Result<(), MuslErr> {
    let sysroot =
        rustc_sysroot(&Path::new(rust_bin_dir).join("rustc")).map_err(MuslErr::Undiagnosed)?;
    musl_std_in(&sysroot)
}

/// `ensure_musl_target` for the callers that have no retry to gate: any failure is
/// simply Broken.
fn require_musl_target(rust_bin_dir: &str) -> Result<(), ProvisionErr> {
    ensure_musl_target(rust_bin_dir).map_err(|e| ProvisionErr::Broken(e.into_message()))
}

pub(crate) fn find_in_path(search_path: &str, bin: &str) -> Option<PathBuf> {
    search_path
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(bin))
        .find(|p| is_exec(p))
}

/// Mirror the old scripts' `>&2` redirections: a captured child's streams go
/// to OUR stderr so stdout stays reserved for the machine-read result.
fn forward_to_stderr(out: &std::process::Output) {
    use std::io::Write;
    let mut err = std::io::stderr();
    let _ = err.write_all(&out.stdout);
    let _ = err.write_all(&out.stderr);
}

/// Missing host tools exit 69. A named but unusable toolchain fails
/// normally. Neither result satisfies a required check.
#[derive(Debug)]
pub(crate) enum ProvisionErr {
    Unavailable(String),
    Broken(String),
}

impl ProvisionErr {
    /// Render for the string-tag exit-code contract the verbs, `bootstrap_stage0`,
    /// and the native gate bodies share: an `Unavailable` gap carries the
    /// [`td_engine::exit::UNPROVISIONED_TAG`] so the CLI maps it to
    /// `EXIT_UNPROVISIONED`; a `Broken` toolchain is untagged so it maps to
    /// `ExitCode::FAILURE` (RED).
    pub(crate) fn tagged(&self) -> String {
        match self {
            ProvisionErr::Unavailable(m) => {
                format!("{}{m}", td_engine::exit::UNPROVISIONED_TAG)
            }
            ProvisionErr::Broken(m) => m.clone(),
        }
    }
}

impl std::fmt::Display for ProvisionErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProvisionErr::Unavailable(m) | ProvisionErr::Broken(m) => f.write_str(m),
        }
    }
}

/// Resolve the control-plane Rust toolchain and return its bin PATH fragment.
/// Require the selected standard library: GNU on td, musl elsewhere. The
/// module documentation specifies lookup order. Never invokes Guix/Guile.
/// A resolved but unusable toolchain is `Broken` (RED); an absent toolchain
/// is `Unavailable`, which callers can report as a provisioning gap.
pub(crate) fn provision_rust(env: &ProvisionEnv) -> Result<String, ProvisionErr> {
    refuse_runtime_host(env)?;
    // 1. Explicitly provided toolchain.
    if let Some(home) = &env.rust_home {
        let b = format!("{home}/bin");
        let bp = Path::new(&b);
        if !(is_exec(&bp.join("rustc")) && is_exec(&bp.join("cargo"))) {
            return Err(ProvisionErr::Broken(format!(
                "TD_RUST_HOME={home} has no bin/rustc + bin/cargo"
            )));
        }
        let tc = toolchain_at(&bp.join("rustc")).map_err(ProvisionErr::Broken)?;
        if env.native_td {
            native_std_in(&tc)?;
        } else {
            musl_std_in(&tc.sysroot).map_err(|e| ProvisionErr::Broken(e.into_message()))?;
        }
        return Ok(tc.bin);
    }

    // 2. rustc + cargo already on PATH — a host-supplied toolchain (rustup's
    //    default, a distro package, or a guix-home profile). This is the primary
    //    guix-free resolution: no /gnu/store pin, just whatever the host provides.
    if let (Some(rustc), Some(cargo)) = (
        find_in_path(&env.search_path, "rustc"),
        find_in_path(&env.search_path, "cargo"),
    ) {
        if let (Some(rd), Some(cd)) = (rustc.parent(), cargo.parent()) {
            let (rb, cb) = (rd.to_string_lossy(), cd.to_string_lossy());
            let tc = toolchain_at(&rustc).map_err(ProvisionErr::Broken)?;
            // Both PATH dirs survive only when the sysroot supplied no bin dir of its
            // own: rustc and cargo can legitimately live apart on a distro host, but a
            // resolved toolchain's bin holds them both.
            let frag = if tc.bin == rb {
                emit_frag(&rb, &cb)
            } else {
                tc.bin.clone()
            };
            // Only a MISSING std is worth a `rustup target add`; a sysroot that could
            // not be asked is a different fault and reds as it stands.
            if env.native_td {
                native_std_in(&tc)?;
                return Ok(frag);
            }
            match musl_std_in(&tc.sysroot) {
                Ok(()) => {}
                Err(MuslErr::Undiagnosed(m)) => return Err(ProvisionErr::Broken(m)),
                Err(MuslErr::Missing(_)) => {
                    // The refused-add case gets its OWN message: `missing` ends with
                    // "add it with `rustup target add …`", and appending "that would
                    // install into a different toolchain" to it tells the operator to
                    // run a command the same sentence just said would not help.
                    rustup_add_musl_target(&env.search_path, &tc.bin).map_err(|why| {
                        ProvisionErr::Broken(format!(
                            "the resolved rust toolchain ({}) lacks the {MUSL_TARGET} static \
                             std and td could not add it: {why}. Add it to THAT toolchain \
                             (`rustup target add --toolchain <its name> {MUSL_TARGET}`), make \
                             it rustup's active toolchain, or set TD_RUST_HOME to a toolchain \
                             whose rust-std already ships the self-contained musl libc.a",
                            tc.bin
                        ))
                    })?;
                    musl_std_in(&tc.sysroot).map_err(|e| ProvisionErr::Broken(e.into_message()))?;
                }
            }
            return Ok(frag);
        }
    }

    if env.native_td {
        return Err(ProvisionErr::Unavailable(
            "td native Rust/Cargo are missing; restore the standard system toolchain".into(),
        ));
    }

    // 3. rustup — fetch the pinned toolchain + the musl target (a host without
    //    rust on PATH).
    if let Some(rustup) = find_in_path(&env.search_path, "rustup") {
        // rustup is PRESENT: every failure past here is a rustup/toolchain fault
        // (install, target-add, a bad `which`), i.e. Broken — a hard RED, not the
        // absent-toolchain skip.
        let ver = &env.rust_version;
        let broken = |m: String| ProvisionErr::Broken(m);
        let install = Command::new(&rustup)
            .args([
                "toolchain",
                "install",
                ver,
                "--profile",
                "minimal",
                "--no-self-update",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| broken(format!("spawn {}: {e}", rustup.display())))?;
        forward_to_stderr(&install);
        if !install.status.success() {
            return Err(broken(format!("rustup could not install toolchain {ver}")));
        }
        // The musl static std is REQUIRED for the +crt-static build.
        let addtarget = Command::new(&rustup)
            .args(["target", "add", "--toolchain", ver, MUSL_TARGET])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| broken(format!("spawn {}: {e}", rustup.display())))?;
        forward_to_stderr(&addtarget);
        if !addtarget.status.success() {
            return Err(broken(format!(
                "rustup could not add the {MUSL_TARGET} target to {ver}"
            )));
        }
        let which = Command::new(&rustup)
            .args(["which", "--toolchain", ver, "rustc"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| broken(format!("spawn {}: {e}", rustup.display())))?;
        if !which.status.success() {
            forward_to_stderr(&which);
            return Err(broken(format!("'rustup which rustc' failed for {ver}")));
        }
        let rustc = String::from_utf8_lossy(&which.stdout).trim().to_string();
        let d = Path::new(&rustc)
            .parent()
            .ok_or_else(|| broken(format!("rustup gave a rootless rustc path `{rustc}'")))?;
        if !(is_exec(&d.join("rustc")) && is_exec(&d.join("cargo"))) {
            return Err(broken(format!(
                "rustup toolchain {ver} at {} lacks rustc+cargo",
                d.display()
            )));
        }
        let db = d.to_string_lossy().into_owned();
        require_musl_target(&db)?;
        return Ok(db);
    }

    Err(ProvisionErr::Unavailable(
        "no Rust toolchain found — set TD_RUST_HOME to a provided toolchain, put rustc+cargo \
         on PATH, or install rustup (DESIGN §Provenance)"
            .to_string(),
    ))
}

fn has_cc(bin_dir: &Path) -> bool {
    is_exec(&bin_dir.join("gcc")) || is_exec(&bin_dir.join("cc"))
}

/// Resolve a C toolchain for host build scripts and network-helper C/assembly.
/// On td this also links the static GNU target; other hosts use musl's bundled
/// linker for the target. Never invokes Guix.
pub(crate) fn provision_cc(env: &ProvisionEnv) -> Result<String, ProvisionErr> {
    refuse_runtime_host(env)?;
    // 1. Explicitly provided toolchain.
    if let Some(home) = &env.cc_home {
        let b = format!("{home}/bin");
        if !has_cc(Path::new(&b)) {
            return Err(ProvisionErr::Broken(format!(
                "TD_CC_HOME={home} has no bin/gcc or bin/cc"
            )));
        }
        return Ok(b);
    }

    // 2. System cc/gcc on PATH — the host-supplied control-plane seed.
    if let Some(cc) =
        find_in_path(&env.search_path, "cc").or_else(|| find_in_path(&env.search_path, "gcc"))
    {
        if let Some(d) = cc.parent() {
            if !has_cc(d) {
                return Err(ProvisionErr::Broken(format!(
                    "the system cc at {} is not usable",
                    d.display()
                )));
            }
            // A user compiler alias does not identify the binutils directory.
            return Ok(env.search_path.clone());
        }
    }

    Err(ProvisionErr::Unavailable(
        "no C toolchain found — set TD_CC_HOME to a provided toolchain or put cc/gcc on PATH \
         (build-essential)"
            .to_string(),
    ))
}

/// [`provision_cc`] for a build that compiles C (cc-rs) rather than
/// only linking. A td image's `cc` is td-link, td's Rust linker, which
/// refuses compile requests; C there builds in the Debian build root, so
/// such a host is unprovisioned for host C, not broken.
pub(crate) fn provision_c_compiler(env: &ProvisionEnv) -> Result<String, ProvisionErr> {
    let path = provision_cc(env)?;
    if host_c_compiler(&path).is_some() || host_cc(&path).is_none() {
        return Ok(path);
    }
    // A named toolchain that cannot compile is broken, not absent.
    if let Some(home) = &env.cc_home {
        return Err(ProvisionErr::Broken(format!(
            "TD_CC_HOME={home}: its cc is td-link, which compiles no C"
        )));
    }
    Err(ProvisionErr::Unavailable(
        "the cc on PATH is td-link, which links Rust and compiles no C; C builds \
         in the Debian build root"
            .to_string(),
    ))
}

/// [`host_cc`] for compiling C: a `cc` that is td-link yields to a `gcc`
/// on the same path that is not.
pub(crate) fn host_c_compiler(path: &str) -> Option<PathBuf> {
    let cc = host_cc(path)?;
    if !is_td_link(&cc) {
        return Some(cc);
    }
    find_in_path(path, "gcc").filter(|gcc| !is_td_link(gcc))
}

/// Whether `cc` resolves to td's link driver.
pub(crate) fn is_td_link(cc: &Path) -> bool {
    cc.canonicalize()
        .is_ok_and(|path| path.file_name().is_some_and(|name| name == "td-link"))
}

/// Preserve the selected compiler, but name a cc alias as gcc when PATH
/// exposes the same executable named gcc there. Shared dispatchers such as
/// ccache must retain cc: their invoked name can select a different compiler.
/// Rust infers linker behavior from the driver name: cc enables bundled LLD,
/// bypassing a host GCC's linker setup.
/// Keep the discovered profile path rather than a canonical store generation.
pub(crate) fn host_cc(path: &str) -> Option<PathBuf> {
    let gcc = find_in_path(path, "gcc");
    let Some(cc) = find_in_path(path, "cc") else {
        return gcc;
    };
    if let Some(gcc) = gcc {
        if let (Ok(cc_target), Ok(gcc_target)) = (cc.canonicalize(), gcc.canonicalize()) {
            if cc_target == gcc_target && cc_target.file_name().is_some_and(|name| name == "gcc") {
                return Some(gcc);
            }
        }
    }
    Some(cc)
}

/// The default target on hosts other than td. Its
/// rust-std (`rust-std-x86_64-unknown-linux-musl`) ships the self-contained musl
/// `libc.a` + crt objects, so a `+crt-static` build links a pure-`std` binary
/// with an EMPTY runtime closure — no host glibc, no gcc-driven crt, and no guix
/// `/gnu/store` glibc:static pin (the retired seed). This is the source of the
/// static libc that replaced `provision_glibc_static` (re #469).
pub(crate) const MUSL_TARGET: &str = "x86_64-unknown-linux-musl";
pub(crate) const GNU_TARGET: &str = "x86_64-unknown-linux-gnu";

pub(crate) fn control_plane_target(env: &ProvisionEnv) -> &'static str {
    if env.native_td {
        GNU_TARGET
    } else {
        MUSL_TARGET
    }
}

pub(crate) fn control_plane_flags(env: &ProvisionEnv, cc: &Path) -> Result<String, String> {
    if !env.native_td {
        return Ok(musl_static_encoded_rustflags());
    }
    td_engine::native_cache::static_flags(cc)
}

/// The target directory td-update built this checkout's builder in, when it
/// named one: only on td, whose updater uses the placed builder's own flags,
/// and only inside this checkout's cache. Cargo still judges what it holds,
/// so a build of other source or flags costs a compile, never a wrong builder.
fn update_target(root: &Path, penv: &ProvisionEnv) -> Option<PathBuf> {
    let named = penv.stage0_target.as_deref().filter(|_| penv.native_td)?;
    let target = std::fs::canonicalize(named).ok()?;
    let cache = std::fs::canonicalize(root.join(".td-build-cache")).ok()?;
    (target != cache && target.starts_with(&cache) && target.is_dir()).then_some(target)
}

/// The rustc flags that fully-static-link a control-plane binary for
/// [`MUSL_TARGET`], as an ordered arg list: `+crt-static` pulls in musl's
/// self-contained `libc.a`; the bundled `rust-lld` (`-C linker=rust-lld -C
/// linker-flavor=ld.lld`, resolved from rustc's own sysroot) links it with NO
/// external `cc`/`ld`. The result has an EMPTY runtime-link closure (no
/// PT_INTERP, no DT_NEEDED, no DT_RUNPATH), so staging it into a build sandbox
/// pulls in no host `lib/` (re #469).
fn musl_static_flags() -> [&'static str; 6] {
    [
        "-C",
        "target-feature=+crt-static",
        "-C",
        "linker=rust-lld",
        "-C",
        "linker-flavor=ld.lld",
    ]
}

/// [`musl_static_flags`] in `CARGO_ENCODED_RUSTFLAGS` form: one rustc ARGUMENT
/// per `\x1f`-separated field. This is cargo's HIGHEST-precedence rustflags
/// source, so it wins UNCONDITIONALLY over any ambient `RUSTFLAGS` — critically,
/// over the guix cargo wrapper, which injects `RUSTFLAGS="… -C linker=<gcc> -C
/// link-arg=-Wl,-rpath,<gcc-lib>"` at RUNTIME (a per-target
/// `CARGO_TARGET_<triple>_RUSTFLAGS` is OUTRANKED by that global `RUSTFLAGS` and
/// silently loses `rust-lld`, relinking with the gcc driver and baking in a
/// mutable guix-home DT_RUNPATH that fails `assert_static`). Every host-side
/// control-plane build site selects these flags through `control_plane_flags`
/// when using musl; the native GNU configuration pins its C linker instead.
pub(crate) fn musl_static_encoded_rustflags() -> String {
    musl_static_flags().join("\u{1f}")
}

/// A scratch dir under the system temp dir, unique per process (pid + a
/// counter — no clock/randomness), removed by `RemoveOnDrop`.
fn scratch_dir(tag: &str) -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for n in 0..1000u32 {
        let d = base.join(format!("td-{tag}.{pid}.{n}"));
        match std::fs::create_dir(&d) {
            Ok(()) => return Ok(d),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("mkdir {}: {e}", d.display())),
        }
    }
    Err(format!(
        "could not create a scratch dir under {}",
        base.display()
    ))
}

/// The old scripts' `trap 'rm -rf "$work"' EXIT` — best-effort cleanup on
/// every exit path, success or error.
struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The host triple from `rustc -vV`'s `host:` line — the triple cargo compiles
/// build scripts / proc-macros for when the primary build targets [`MUSL_TARGET`].
pub(crate) fn rustc_host_triple(rustc: &Path) -> Result<String, String> {
    let vv = Command::new(rustc)
        .arg("-vV")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn {}: {e}", rustc.display()))?;
    if !vv.status.success() {
        return Err(format!("`rustc -vV` failed for {}", rustc.display()));
    }
    String::from_utf8_lossy(&vv.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|s| s.trim().to_string())
        .ok_or_else(|| format!("no `host:` line in `rustc -vV` from {}", rustc.display()))
}

/// cargo normalizes BOTH `-` and `.` to `_` in the `CARGO_TARGET_<triple>_*`
/// env-var name (host triples are dot-free today, but match cargo's rule exactly).
pub(crate) fn target_linker_var(triple: &str) -> String {
    format!(
        "CARGO_TARGET_{}_LINKER",
        triple.to_uppercase().replace(['-', '.'], "_")
    )
}

/// Produce a STAGE0 td-builder from the checked-in builder/ source using ONLY
/// a host Rust toolchain — NO guix daemon, NO Guile, NO host shell. Writes
/// OUT_DIR/bin/td-builder and returns its path and origin. td-builder has ZERO external
/// crate deps (std-only), so the OFFLINE `--frozen` build needs only
/// rustc/cargo (+ a host cc to link the build script); it runs under a CLEARED
/// environment with only the provisioned toolchain on PATH (the old `env -i`).
///
/// Both target configurations require a static binary with no startup runtime
/// closure. Musl uses its bundled linker; native td uses the declared C linker.
/// The host build script links with the provisioned cc and is never placed.
///
/// PREBUILT ([`update_target`]) is a target directory to build in instead of
/// a fresh one.
fn bootstrap_stage0(
    root: &Path,
    penv: &ProvisionEnv,
    out_dir: &Path,
    resume_cold: bool,
    prebuilt: Option<PathBuf>,
) -> Result<(PathBuf, &'static str), String> {
    // Keep missing tools distinct from a compiler that failed.
    let rustpath = provision_rust(penv).map_err(|e| e.tagged())?;
    let ccpath = provision_cc(penv).map_err(|e| e.tagged())?;
    // A host toolchain may live under a Guix profile. The placed helper's
    // static startup closure, checked below, keeps host runtime DSOs out.
    let bootpath = format!("{rustpath}:{ccpath}");

    let work = scratch_dir("stage0-boot")?;
    let _work_guard = RemoveOnDrop(work.clone());
    // Resolve cargo/rustc/cc to absolute paths ourselves — the child's PATH is
    // the cleared bootpath, and the binaries we exec/pin must come from it.
    let cargo = find_in_path(&bootpath, "cargo")
        .ok_or_else(|| format!("no cargo on the provisioned toolchain PATH ({bootpath})"))?;
    let rustc = find_in_path(&bootpath, "rustc")
        .ok_or_else(|| format!("no rustc on the provisioned toolchain PATH ({bootpath})"))?;
    // Links the HOST build script only; `cc` may not exist by that name (a guix
    // profile exposes only `gcc`), so pin gcc/cc explicitly as the host linker.
    let cc = host_cc(&bootpath)
        .ok_or_else(|| format!("no cc/gcc on the provisioned toolchain PATH ({bootpath})"))?;
    let host_triple = rustc_host_triple(&rustc)?;
    let target = control_plane_target(penv);
    // Even a resumed cold placement provisions the toolchain with Guix
    // hidden. Only the independent compilation can be reused.
    let cold = if resume_cold {
        shared::ColdBuild::new(root, penv, &bootpath, [&cargo, &rustc, &cc])
    } else {
        None
    };
    if let Some(cache) = &cold {
        if let Some(path) = builder_lineage_dir()
            .ok()
            .and_then(|dir| cache.restore(out_dir, &dir))
        {
            eprintln!("td-builder: cold start: reused checkout compilation, placing afresh");
            return Ok((path, "resumed"));
        }
        if out_dir.exists() {
            std::fs::remove_dir_all(out_dir).map_err(|_| "clear cold build scratch")?;
        }
    }
    if resume_cold {
        shared::ColdBuild::invalidate(root)?;
    }
    // A build there may predate this run, so it is not a cold comparison's
    // baseline ("built").
    let how = if prebuilt.is_some() {
        "update"
    } else {
        "built"
    };
    let target_dir = prebuilt.unwrap_or_else(|| work.join("target"));
    let grant = crate::check_memory::compile_grant(forge_mode());
    let mut build = Command::new(&cargo);
    build.env_clear();
    // Encoded flags outrank host Cargo wrappers. Explicit --target keeps
    // static flags off host-kind build scripts and proc macros.
    if penv.native_td {
        td_engine::native_cache::configure(&mut build, &cc)?;
    } else {
        build
            .envs(td_engine::native_cache::STATIC_SETTINGS.iter().copied())
            .env("CARGO_ENCODED_RUSTFLAGS", control_plane_flags(penv, &cc)?)
            .env(target_linker_var(&host_triple), &cc);
    }
    build
        .env("PATH", &bootpath)
        .env("RUSTC", &rustc)
        .env("HOME", &work)
        .env("CARGO_HOME", work.join("cargo"))
        .env("CARGO_BUILD_JOBS", grant.jobs().to_string())
        .args([
            "build",
            "--release",
            "--offline",
            "--frozen",
            "--target",
            target,
            "--manifest-path",
        ])
        .arg(root.join("builder/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .current_dir(root)
        .stdin(Stdio::null());
    let build = provisioning_output(&mut build, false)
        .map_err(|e| format!("spawn {}: {e}", cargo.display()))?;
    drop(grant);
    if !crate::host_bin::forge_live_log() {
        forward_to_stderr(&build);
    }
    if !build.status.success() {
        keep_failure(build.stdout);
        return Err("the stage0 cargo build failed (see stderr)".to_string());
    }

    let built = target_dir.join(target).join("release/td-builder");
    let bin_dir = out_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| format!("mkdir {}: {e}", bin_dir.display()))?;
    let dest = bin_dir.join("td-builder");
    std::fs::copy(&built, &dest)
        .map_err(|e| format!("copy {} -> {}: {e}", built.display(), dest.display()))?;
    // Enforce the no-leakage invariant at the SOURCE: the placed builder MUST be
    // fully static (no PT_INTERP, no DT_NEEDED, no run-path). If a future
    // toolchain silently linked it dynamically, fail here rather than stage its
    // host lib/ into a sandbox (re #469).
    crate::elf::assert_static(&dest)?;
    // Smoke: RUN the just-placed static builder (its bare-invocation sentinel).
    // `assert_static` proves the SHAPE; this proves it actually runs — a broken
    // toolchain (missing/incompatible musl std) would link but fail to execute.
    let smoke = Command::new(&dest)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn placed stage0 builder {}: {e}", dest.display()))?;
    if !smoke.status.success() {
        forward_to_stderr(&smoke);
        return Err(format!(
            "the placed static stage0 builder {} does not run (exit {:?}) — the provisioned \
             rust toolchain's {target} std may be broken or incompatible (re #469)",
            dest.display(),
            smoke.status.code()
        ));
    }
    if let Some(cache) = cold {
        cache.publish(&dest);
    }
    Ok((dest, how))
}

/// The shared build area (the ladder's outputs, lineage records):
/// `TD_DAEMON_DIR` or `$HOME/.td/build-daemon`. The stage0 lineage record
/// RE-DERIVES its path here rather than trusting an argv (re #469 round-8).
/// Engine-side, since a build sandbox binds it (see `engine_set`); the check
/// loop imports it.
pub(crate) fn daemon_runtime_dir() -> Result<PathBuf, String> {
    match std::env::var("TD_DAEMON_DIR") {
        Ok(v) if !v.trim().is_empty() => Ok(PathBuf::from(v)),
        _ => {
            let home =
                std::env::var("HOME").map_err(|_| "no HOME for TD_DAEMON_DIR".to_string())?;
            Ok(Path::new(&home).join(".td/build-daemon"))
        }
    }
}

/// The DERIVED builder-lineage registry dir (re #469 round-10 P0 #2): one
/// record per NAR hash of a builder tree that `stage0_place` ITSELF compiled
/// from this repo's builder/ source and placed. `ControlPlaneBuilder` typing
/// REQUIRES a record here (`verify_builder_lineage` in main): content
/// addressing (`authenticate_ca_db`) proves a TD_BUILDER_* tree's INTEGRITY,
/// not its ORIGIN — `store-add-builder` is placement mechanics anyone can run
/// over any self-addressed tree, so the origin claim must come from the one
/// code path that actually produced the builder. Derived like the blessed
/// seed-closure db (no argv/env-of-the-moment selects it per request), and in
/// the same trust domain: a same-user writer can forge a record at the derived
/// location; a provenance db another account owns is the #472 follow-on.
pub(crate) fn builder_lineage_dir() -> Result<PathBuf, String> {
    Ok(daemon_runtime_dir()?.join("builder-lineage"))
}

/// The registry filename for a `sha256:<hex>` NAR hash — validated so a db-
/// supplied hash can never traverse out of the registry dir.
fn lineage_key(nar_hash: &str) -> Result<String, String> {
    let hex = nar_hash
        .strip_prefix("sha256:")
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| format!("builder lineage: malformed NAR hash `{nar_hash}'"))?;
    Ok(hex.to_string())
}

/// Record lineage for a placed builder tree, keyed by its NAR hash. Idempotent
/// (tmp + atomic rename): concurrent placers of the same bytes converge on the
/// same record; a pre-existing record is left untouched.
pub(crate) fn record_builder_lineage_in(
    dir: &Path,
    nar_hash: &str,
    canonical: &str,
    source_fp: &str,
) -> Result<(), String> {
    let key = lineage_key(nar_hash)?;
    let f = dir.join(&key);
    if f.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let tmp = dir.join(format!("{key}.tmp.{}", std::process::id()));
    std::fs::write(
        &tmp,
        format!("td-builder-lineage v1\ncanonical {canonical}\nsource-fp {source_fp}\n"),
    )
    .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &f)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), f.display()))
}

/// Is a lineage record present (and well-formed) for this NAR hash?
pub(crate) fn builder_lineage_recorded_in(dir: &Path, nar_hash: &str) -> Result<bool, String> {
    let f = dir.join(lineage_key(nar_hash)?);
    match std::fs::read_to_string(&f) {
        Ok(t) => Ok(t.starts_with("td-builder-lineage v1")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("read {}: {e}", f.display())),
    }
}

/// Ensure the placed builder's lineage record exists: read the placement db's
/// hashed row for CB and record it. Runs on BOTH the memo-hit and slow paths of
/// `stage0_place`, so a placement made before the lineage registry existed is
/// enrolled the next time it is resolved (warm caches keep working).
fn ensure_builder_lineage(db: &Path, cb: &str, source_fp: &str) -> Result<(), String> {
    let data = std::fs::read(db).map_err(|e| format!("read {}: {e}", db.display()))?;
    let rows = crate::store_db_read::Db::open(data)?.hashes_by_path()?;
    let hash = rows
        .get(cb)
        .ok_or_else(|| format!("builder db {} has no hashed row for {cb}", db.display()))?;
    record_builder_lineage_in(&builder_lineage_dir()?, hash, cb, source_fp)
}

/// A forge guest's run (CHECKS.md, "Forge mode"): no check's tool placement
/// answers from a memo or shared slot, which code the run executed could
/// have written before the lookup.
pub(crate) fn forge_mode() -> bool {
    std::env::var_os(td_engine::exit::CHECK_FORGE_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

const FORGE_MISS: &str = "forge mode answers from no placement memo";

/// A check's stage0 memo lookup, which forge mode never makes.
fn check_memo(
    usage: Stage0Use,
    hit: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    match usage {
        Stage0Use::Check | Stage0Use::ColdBaseline if forge_mode() => Err(FORGE_MISS.into()),
        _ => hit(),
    }
}

/// A check's evaluator memo lookup (`share`), which forge mode never makes.
fn eval_memo(share: bool, hit: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    if share && forge_mode() {
        return Err(FORGE_MISS.into());
    }
    hit()
}

/// A valid memo: the recorded fingerprint matches AND the placement + db are
/// present and intact. Returns the memoized canonical store path.
#[derive(Clone, Copy)]
enum Stage0Use {
    /// The `stage0-place` verb, which may build where the updater did.
    Placement,
    Standalone,
    Check,
    ColdBaseline,
    ColdResume,
}

/// The memo, or WHY it could not be reused. A miss costs a compile, which in the
/// loop sandbox is not merely slow but impossible (no toolchain there), so the
/// reason has to be legible — "unprovisioned" alone sends the reader looking for
/// a missing toolchain when the real event is a memo that did not match.
fn stage0_memo_hit(
    meta: &Path,
    fp: &str,
    store: &Path,
    db: &Path,
    usage: Stage0Use,
) -> Result<String, String> {
    let text =
        std::fs::read_to_string(meta).map_err(|e| format!("no memo at {}: {e}", meta.display()))?;
    let mut lines = text.lines();
    let old_fp = lines
        .next()
        .ok_or_else(|| format!("memo {} is empty", meta.display()))?;
    let cb = lines
        .next()
        .ok_or_else(|| format!("memo {} has no placement line", meta.display()))?
        .trim();
    if cb.is_empty() {
        return Err(format!("memo {} names no placement", meta.display()));
    }
    if old_fp != fp {
        return Err(format!(
            "builder source fingerprint moved (memo {old_fp}, tree {fp})"
        ));
    }
    // The cold gate compares exact bytes, including host-specific symbols.
    if matches!(usage, Stage0Use::ColdBaseline) && lines.next() != Some("built") {
        return Err("cold comparison requires a worktree-built baseline".into());
    }
    let name = Path::new(cb)
        .file_name()
        .ok_or_else(|| format!("memo names a malformed placement `{cb}'"))?;
    let placed = store.join(name).join("bin/td-builder");
    if !is_exec(&placed) {
        return Err(format!("placement {} is missing", placed.display()));
    }
    if !std::fs::metadata(db).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err(format!("builder db {} is missing or empty", db.display()));
    }
    Ok(cb.to_string())
}

fn builder_paths(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
    (
        base.join("store"),
        base.join("builder.db"),
        base.join(".stage0-meta"),
    )
}

/// Gate bodies only consume the placements prepared before entering the sandbox.
pub(crate) fn prepared_builder(root: &Path, base: &Path) -> Result<String, String> {
    let (store, db, meta) = builder_paths(base);
    stage0_memo_hit(
        &meta,
        &builder_source_fingerprint(root)?,
        &store,
        &db,
        Stage0Use::Standalone,
    )
}

pub(crate) fn prepared_evaluator(root: &Path, base: &Path) -> Result<String, String> {
    recipe_eval_memo_hit(
        &base.join(".recipe-eval-meta"),
        &crate::tree_fingerprint(&recipe_eval_fp_roots(root)?)?,
    )
}

/// Every path an embed in `files` names (`include_str!`, `include_bytes!`,
/// `include!` or `#[path]`, as td_engine::embed_scan reads them), resolved
/// against the file that names it, keeping only those that exist (so a
/// marker spelled in a string cannot invent a root).
///
/// DERIVED, not listed: the recipes crate embeds TARGET-crate sources from
/// outside `recipes/` — td-init, td-login, td-util and eight more — and a fixed
/// root list would silently miss them, leaving the memo to serve an evaluator
/// that emits yesterday's source as this build's recipe. Deriving it means a new
/// `include_str!` is covered without anyone remembering to edit this.
fn embedded_include_paths(files: &[PathBuf]) -> Result<Vec<String>, String> {
    use td_engine::embed_scan::{
        embed_literals, has_computed_embed_beyond_out_dir, production_code, strip_comments,
    };
    let mut out = Vec::new();
    for f in files {
        let (Some(dir), Ok(text)) = (f.parent(), std::fs::read_to_string(f)) else {
            continue;
        };
        // Fail CLOSED on a composed path (`concat!`/`env!`) in compiled
        // code: the literal scan cannot resolve one, and dropping it silently
        // is how a compile input escapes the fingerprint — the whole hazard
        // here. A build script's OUT_DIR output is the exception: the build
        // script and the sources it scans are roots (recipes/build.rs also
        // lists the repo's td-* crates, which is not). Any other nested macro
        // is a demand to extend embed_scan, not no input.
        if has_computed_embed_beyond_out_dir(&production_code(&text)) {
            return Err(format!(
                "{}: an embed takes a composed path, which the fingerprint scan \
                 cannot resolve — extend embed_scan before using this form",
                f.display()
            ));
        }
        // A literal naming nothing on disk is prose, not an input; tests'
        // embeds only widen. Canonicalize so one file reached by two
        // spellings hashes once.
        for (_, p) in embed_literals(&strip_comments(&text)) {
            let joined = dir.join(p);
            if joined.is_file() {
                let c = std::fs::canonicalize(&joined).unwrap_or(joined);
                out.push(c.to_string_lossy().into_owned());
            }
        }
    }
    Ok(out)
}

/// The evaluator's compile inputs — the mirror of the stage0 roots below, with
/// `recipes/` in place of `builder/`, PLUS everything the crate embeds (above)
/// and the helper implementation/entry script a memo hit skips.
/// The seed-digest table is `include_str!`d into td-recipe-eval too, so a
/// new pin must not leave a stale compiled table in force.
fn recipe_eval_fp_roots(root: &Path) -> Result<Vec<String>, String> {
    let mut roots: Vec<String> = [
        "recipes/src",
        "recipes/build.rs",
        "recipes/Cargo.toml",
        "engine/src",
        "engine/Cargo.toml",
        "Cargo.toml",
        "Cargo.lock",
        "seed/seed-digests.txt",
        "seed/local-source-roster.txt",
        "tests/recipe-eval-tool.sh",
        "builder/src/stage0.rs",
    ]
    .iter()
    .map(|p| root.join(p).to_string_lossy().into_owned())
    .collect();
    // Scan the two crates compiled INTO the evaluator. Only `.rs` can carry a
    // macro, and the fingerprint reads every file again to hash it.
    let scan: Vec<String> = ["recipes/src", "engine/src"]
        .iter()
        .map(|p| root.join(p).to_string_lossy().into_owned())
        .collect();
    let rs: Vec<PathBuf> = crate::regular_files_under(&scan)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();
    let mut embedded = embedded_include_paths(&rs)?;
    embedded.sort();
    embedded.dedup();
    roots.extend(embedded);
    Ok(roots)
}

/// The evaluator memo, or WHY it cannot serve.
fn recipe_eval_memo_hit(meta: &Path, fp: &str) -> Result<String, String> {
    let text =
        std::fs::read_to_string(meta).map_err(|e| format!("no memo at {}: {e}", meta.display()))?;
    let mut lines = text.lines();
    let old_fp = lines
        .next()
        .ok_or_else(|| format!("memo {} is empty", meta.display()))?;
    let bin = lines
        .next()
        .ok_or_else(|| format!("memo {} has no binary line", meta.display()))?
        .trim();
    if bin.is_empty() {
        return Err(format!("memo {} names no binary", meta.display()));
    }
    if old_fp != fp {
        return Err(format!(
            "recipes source fingerprint moved (memo {old_fp}, tree {fp})"
        ));
    }
    if !is_exec(Path::new(bin)) {
        return Err(format!("built evaluator {bin} is missing"));
    }
    // Unlike stage0's, this memo names a REWRITABLE path, so the path alone
    // vouches for nothing: a later build that lands bytes there and then fails
    // its static assertion writes no memo, and a revert would serve those bytes
    // under this fingerprint. Bind the contents.
    let want = lines
        .next()
        .ok_or_else(|| format!("memo {} records no digest", meta.display()))?
        .trim();
    let got =
        crate::sha256::sha256_file(Path::new(bin)).map_err(|e| format!("sha256 {bin}: {e}"))?;
    if got != want {
        return Err(format!("built evaluator {bin} is not the one memoized"));
    }
    Ok(bin.to_string())
}

/// Build td-recipe-eval under BASE and return its path, memoized on the recipes
/// source exactly as [`stage0_place`] memoizes the builder.
///
/// Speed is not the point: a HIT needs no toolchain, so the loop sandbox — which
/// has none, by design — can reuse what the host prelude built. A MISS still
/// needs a compiler, so only the prelude can serve one.
pub(crate) fn recipe_eval_place(root: &Path, base: &Path) -> Result<String, String> {
    recipe_eval_inner(root, base, false, &mut "")
}

pub(crate) fn recipe_eval_for_check(root: &Path, base: &Path) -> Result<String, String> {
    let started = std::time::Instant::now();
    let mut source = "failed";
    let result = recipe_eval_inner(root, base, true, &mut source);
    crate::check_timing::recipe_eval(started.elapsed(), source);
    result
}

fn recipe_eval_inner(
    root: &Path,
    base: &Path,
    share: bool,
    source: &mut &'static str,
) -> Result<String, String> {
    let meta = base.join(".recipe-eval-meta");
    let fp = crate::tree_fingerprint(&recipe_eval_fp_roots(root)?)?;

    // Fast path: a valid memo needs no lock (warm loops skip the compile AND the
    // lock wait).
    if let Ok(bin) = eval_memo(share, || recipe_eval_memo_hit(&meta, &fp)) {
        ensure_recipe_eval_sentinel(base, &bin)?;
        *source = "local";
        return Ok(bin);
    }

    // Slow path: serialize builders sharing BASE, then re-check — a waiter may
    // now find the holder's fresh memo.
    std::fs::create_dir_all(base).map_err(|e| format!("mkdir {}: {e}", base.display()))?;
    let lock_path = base.join(".recipe-eval.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    let fp = crate::tree_fingerprint(&recipe_eval_fp_roots(root)?)?;
    let why = match eval_memo(share, || recipe_eval_memo_hit(&meta, &fp)) {
        Ok(bin) => {
            ensure_recipe_eval_sentinel(base, &bin)?;
            *source = "waited";
            return Ok(bin);
        }
        Err(why) => why,
    };
    let penv = ProvisionEnv::from_env(root);
    let slot = share
        .then(|| Slot::for_check(root, &penv, Tool::Evaluator))
        .flatten();
    let (built, how) = match slot.as_ref().and_then(|s| s.restore(base)) {
        Some(path) => (path, "shared"),
        None => {
            eprintln!(
                "td-builder: recipe-eval-place: rebuilding under {} — {why}",
                base.display()
            );
            (build_recipe_eval(root, base, &penv)?, "built")
        }
    };
    let bin = built.to_str().ok_or("evaluator path is not UTF-8")?;
    let digest =
        crate::sha256::sha256_file(Path::new(bin)).map_err(|e| format!("sha256 {bin}: {e}"))?;
    if crate::tree_fingerprint(&recipe_eval_fp_roots(root)?)? != fp
        || slot.as_ref().is_some_and(|s| !s.matches(root, &penv))
    {
        return Err("evaluator inputs changed during placement".into());
    }
    std::fs::write(&meta, format!("{fp}\n{bin}\n{digest}\n"))
        .map_err(|e| format!("write {}: {e}", meta.display()))?;
    ensure_recipe_eval_sentinel(base, bin)?;
    if how == "built" {
        let _ = slot.and_then(|s| s.publish(root, &penv, &built));
    }
    *source = how;
    Ok(bin.to_string())
}

/// Build the evaluator directly; the legacy script is only a CLI entry shim.
fn build_recipe_eval(root: &Path, base: &Path, penv: &ProvisionEnv) -> Result<PathBuf, String> {
    let (target_dir, target) = evaluator_cargo(root, base, penv, true)?;
    let binary = target_dir.join(target).join("release/td-recipe-eval");
    if !is_exec(&binary) {
        return Err(format!("evaluator is not executable: {}", binary.display()));
    }
    crate::elf::assert_static(&binary)?;
    Ok(binary)
}

/// The native workspace preflight doesn't exercise the static control-plane target.
pub(crate) fn test_recipe_eval(root: &Path, base: &Path) -> Result<(), String> {
    evaluator_cargo(root, base, &ProvisionEnv::from_env(root), false).map(|_| ())
}

/// What the last control-plane Cargo that failed in a forge run wrote. The
/// check loop takes it for the run's manifest, which no engine file writes.
static FAILURE: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

fn keep_failure(output: Vec<u8>) {
    if forge_mode() {
        *FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = output;
    }
}

pub(crate) fn take_failure() -> Vec<u8> {
    std::mem::take(&mut FAILURE.lock().unwrap_or_else(|e| e.into_inner()))
}

// Placement commands reserve stdout for the placed path. The test command
// also needs a private copy of libtest's stdout to check the passing count.
// Live, the output has both streams, for `take_failure`.
fn provisioning_output(cmd: &mut Command, tests: bool) -> std::io::Result<std::process::Output> {
    if crate::host_bin::forge_live_log() {
        let admission = td_engine::allocation::Alloc::UNLIMITED;
        crate::host_bin::live_joined(&admission, cmd, &mut std::io::stderr(), tests)
    } else {
        cmd.output()
    }
}

fn evaluator_cargo(
    root: &Path,
    base: &Path,
    penv: &ProvisionEnv,
    release: bool,
) -> Result<(PathBuf, &'static str), String> {
    let rustpath = provision_rust(penv).map_err(|error| error.tagged())?;
    let ccpath = provision_cc(penv).map_err(|error| error.tagged())?;
    let cargo = find_in_path(&rustpath, "cargo").ok_or("no provisioned cargo")?;
    let rustc = find_in_path(&rustpath, "rustc").ok_or("no provisioned rustc")?;
    let cc = host_cc(&ccpath).ok_or("no provisioned C compiler")?;
    let host = rustc_host_triple(&rustc)?;
    let target = control_plane_target(penv);
    let flags = control_plane_flags(penv, &cc)?;
    std::fs::create_dir_all(base).map_err(|error| error.to_string())?;
    let base = std::fs::canonicalize(base)
        .map_err(|error| format!("resolve {}: {error}", base.display()))?;
    let target_dir = base
        .join("target")
        .join(td_engine::native_cache::key(&[&cargo, &rustc, &cc])?);
    let home = base.join("home");
    std::fs::create_dir_all(&home)
        .map_err(|error| format!("create evaluator home {}: {error}", home.display()))?;
    let grant = crate::check_memory::compile_grant(forge_mode());
    let mut cargo = Command::new(cargo);
    let log_path = base.join("build.log");
    let live = crate::host_bin::forge_live_log();
    if release {
        cargo
            .env_clear()
            .env("HOME", &home)
            .args(["build", "--release"]);
        if !live {
            let log = std::fs::File::create(&log_path)
                .map_err(|error| format!("create evaluator log {}: {error}", log_path.display()))?;
            let stderr = log
                .try_clone()
                .map_err(|error| format!("clone evaluator log {}: {error}", log_path.display()))?;
            cargo.stdout(log).stderr(stderr);
        }
    } else {
        cargo.arg("test").stderr(Stdio::inherit());
    }
    let suffix = if release {
        ""
    } else {
        penv.search_path.as_str()
    };
    let separator = if suffix.is_empty() { "" } else { ":" };
    crate::sandbox::die_with_parent(&mut cargo);
    cargo
        .args([
            "--offline",
            "--frozen",
            "--target",
            target,
            "--manifest-path",
        ])
        .arg(root.join("recipes/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .current_dir(root)
        .env("PATH", format!("{rustpath}:{ccpath}{separator}{suffix}"))
        .env("RUSTC", rustc)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .env(target_linker_var(&host), cc)
        .env("CARGO_HOME", home)
        .env("CARGO_BUILD_JOBS", grant.jobs().to_string())
        .stdin(Stdio::null());
    let output = provisioning_output(&mut cargo, !release)
        .map_err(|error| format!("spawn evaluator Cargo: {error}"))?;
    drop(grant);
    let status = output.status;
    if !release {
        use std::io::Write;
        if !live {
            std::io::stdout()
                .write_all(&output.stdout)
                .map_err(|_| "cannot write evaluator test output")?;
        }
        if status.success() && !crate::cargo_test_reported_nonzero_tests(&output.stdout) {
            return Err("evaluator Cargo test reported no passing tests".into());
        }
    }
    if !status.success() {
        let action = if release {
            if !live {
                eprintln!("evaluator build log: {}", log_path.display());
                report_evaluator_log_tail(&log_path);
            }
            "build"
        } else {
            "test"
        };
        keep_failure(output.stdout);
        return Err(format!("evaluator Cargo {action} failed ({status})"));
    }
    Ok((target_dir, target))
}

fn report_evaluator_log_tail(path: &Path) {
    use std::io::{Read, Seek, SeekFrom};
    let result = (|| -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(16 * 1024)))?;
        let mut tail = Vec::with_capacity(16 * 1024);
        file.take(16 * 1024).read_to_end(&mut tail)?;
        Ok(tail)
    })();
    match result {
        Ok(tail) => eprintln!(
            "evaluator build log tail:\n{}",
            String::from_utf8_lossy(&tail)
        ),
        Err(error) => eprintln!(
            "could not read evaluator build log {}: {error}",
            path.display()
        ),
    }
}

/// Keep `recipe-eval-path` naming the binary the memo just served. The tool
/// build and memo-hit paths both maintain it because the check loop
/// (check_loop.rs) reads the sentinel, not the memo, so a hit that left it
/// absent or stale would send it elsewhere.
fn ensure_recipe_eval_sentinel(base: &Path, bin: &str) -> Result<(), String> {
    let sentinel = base.join("recipe-eval-path");
    if std::fs::read_to_string(&sentinel).is_ok_and(|t| t.trim() == bin) {
        return Ok(());
    }
    // Atomic: the fast path runs WITHOUT the place lock, and a truncating write
    // lets a concurrent gate read an empty sentinel and red with no cause.
    crate::write_atomic(&sentinel, format!("{bin}\n").as_bytes())
}

fn builder_fp_roots(root: &Path) -> Vec<String> {
    td_engine::builder_inputs::roots()
        .map(|p| root.join(p).to_string_lossy().into_owned())
        .collect()
}

fn builder_source_fingerprint(root: &Path) -> Result<String, String> {
    crate::tree_fingerprint(&builder_fp_roots(root))
}

/// Produce a stage0 td-builder and PLACE it into a td-owned store under BASE
/// using STAGE0'S OWN `store-add-builder` (stage0 places itself — no
/// guix-built td-builder anywhere). Writes BASE/{store/<base>/…, builder.db,
/// .stage0-meta} and returns the placed builder's canonical store path (Cb).
///
/// Memoized: .stage0-meta records (builder-source fingerprint, Cb, origin); a call
/// whose fingerprint matches AND whose placement is intact reuses it, so warm
/// loops skip the ~8s compile. Concurrent placers sharing BASE serialize on
/// BASE/.stage0.lock (double-checked memo after the lock) — the check-engine
/// smoke tier runs several stage0-using gates at once, and unserialized
/// `store-add-builder`s collide ("File exists").
pub(crate) fn stage0_place(root: &Path, base: &Path) -> Result<String, String> {
    stage0_inner(root, base, Stage0Use::Standalone, &mut "")
}

/// [`stage0_place`] for the `stage0-place` verb, which td-update's warm runs.
pub(crate) fn stage0_place_command(root: &Path, base: &Path) -> Result<String, String> {
    stage0_inner(root, base, Stage0Use::Placement, &mut "")
}

/// Called by the warm builder only after entering the Guix-free namespace.
pub(crate) fn cold_placement(root: &Path, base: &Path, resume: bool) -> Result<String, String> {
    let fresh = !shared::shared_tools_allowed();
    if shared::ColdBuild::prepare(root, resume, fresh)? {
        stage0_inner(root, base, Stage0Use::ColdResume, &mut "")
    } else {
        stage0_place(root, base)
    }
}

pub(crate) fn stage0_for_check(root: &Path, base: &Path, cold: bool) -> Result<String, String> {
    let started = std::time::Instant::now();
    let mut source = "failed";
    let usage = if cold {
        Stage0Use::ColdBaseline
    } else {
        Stage0Use::Check
    };
    let result = stage0_inner(root, base, usage, &mut source);
    crate::check_timing::stage0(started.elapsed(), source);
    result
}

fn stage0_inner(
    root: &Path,
    base: &Path,
    usage: Stage0Use,
    source: &mut &'static str,
) -> Result<String, String> {
    let penv = ProvisionEnv::from_env(root);
    let (store, db, meta) = builder_paths(base);

    // Fingerprint the builder source the stage0 is compiled from — reuse only
    // if unchanged. Absolute roots: the caller's cwd must not matter. The
    // seed-digest table AND the local-source roster are both `include_str!`-compiled
    // INTO the builder (main.rs SEED_DIGESTS, LOCAL_SOURCE_ROSTER), so they are
    // genuine compile inputs to the placed binary and MUST be fingerprinted too —
    // otherwise adding a source pin (a new seed-digests row) or a local-source
    // declaration (a new roster row) leaves the prior placement's compiled tables
    // in force and the new pin/declaration reads as unpinned (re #469 /
    // local-source-roster split). The builder now compiles the shared `td-engine`
    // lib (JSON + SHA-256 + local-source staging) as a path dependency, resolved
    // through the workspace-root Cargo.toml/Cargo.lock (which also carry the
    // release profile + member set), so engine/src, engine/Cargo.toml, and both
    // workspace-root files are compile inputs and join the fingerprint too — else
    // an engine edit leaves a stale placement in force. ready.rs also compiles
    // td-review's shared reviewer transport parser.
    let fp = builder_source_fingerprint(root)?;
    // The fingerprint keys on the builder SOURCE only. The musl static binary is
    // self-contained (its runtime closure is empty), so any conforming host
    // toolchain that builds this source yields an equivalent, correct builder —
    // unlike the retired glibc:static path, a toolchain change carries no
    // crash-risk that would force a re-place (re #469).

    // Fast path: a valid memo needs no lock (warm loops skip the compile AND
    // the lock wait).
    if let Ok(cb) = check_memo(usage, || stage0_memo_hit(&meta, &fp, &store, &db, usage)) {
        ensure_builder_lineage(&db, &cb, &fp)?;
        *source = "local";
        return Ok(cb);
    }

    // Slow path: serialize build+place across concurrent placers sharing BASE.
    std::fs::create_dir_all(base).map_err(|e| format!("mkdir {}: {e}", base.display()))?;
    let lock_path = base.join(".stage0.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    // Double-checked: a placer that waited for the lock may now find the
    // holder's fresh memo — reuse it rather than rebuild+re-place.
    let fp = builder_source_fingerprint(root)?;
    let why = match check_memo(usage, || stage0_memo_hit(&meta, &fp, &store, &db, usage)) {
        Ok(cb) => {
            ensure_builder_lineage(&db, &cb, &fp)?;
            *source = "waited";
            return Ok(cb);
        }
        Err(why) => why,
    };
    let work = scratch_dir("stage0-place")?;
    let _work_guard = RemoveOnDrop(work.clone());
    let s0_dir = work.join("s0");
    let slot = matches!(usage, Stage0Use::Check)
        .then(|| Slot::for_check(root, &penv, Tool::Builder))
        .flatten();
    let (s0, how) = match slot.as_ref().and_then(|s| s.restore(&s0_dir)) {
        Some(path) => (path, "shared"),
        None => {
            // Discard any incomplete restoration before the cold build.
            if s0_dir.exists() {
                std::fs::remove_dir_all(&s0_dir).map_err(|_| "clear stage0 scratch")?;
            }
            eprintln!(
                "td-builder: stage0-place: preparing under {} — {why}",
                base.display()
            );
            let prebuilt = (matches!(usage, Stage0Use::Placement)
                && shared::shared_tools_allowed())
            .then(|| update_target(root, &penv))
            .flatten();
            let resume = matches!(usage, Stage0Use::ColdResume);
            bootstrap_stage0(root, &penv, &s0_dir, resume, prebuilt)?
        }
    };
    if !is_exec(&s0) {
        return Err("bootstrap produced no stage0 td-builder".to_string());
    }

    // 2. stage0 places ITSELF into the td store (its OWN store-add-builder;
    //    refs are scanned vs the seed-scan dir's entries — a readdir). The
    //    static builder embeds NO external store paths in its runtime closure, so
    //    the scan is vacuous: pass an EMPTY dir so no candidate matches (in
    //    particular the guix rust-sysroot strings in std panic metadata are NOT
    //    registered as refs) → a self-only closure, exactly right guix-free.
    std::fs::create_dir_all(&store).map_err(|e| format!("mkdir {}: {e}", store.display()))?;
    let seedscan = work.join("empty-seedscan");
    std::fs::create_dir_all(&seedscan).map_err(|e| format!("mkdir {}: {e}", seedscan.display()))?;
    let unchanged = || -> Result<(), String> {
        if builder_source_fingerprint(root)? != fp
            || slot.as_ref().is_some_and(|s| !s.matches(root, &penv))
        {
            return Err("builder inputs changed during placement".into());
        }
        Ok(())
    };
    unchanged()?;
    // store-add-builder replaces the single-row database. Never leave
    // an old memo pointing into it if placement fails or is interrupted.
    match std::fs::remove_file(&meta) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("could not invalidate the previous stage0 memo".into()),
    }
    let place = Command::new(&s0)
        .args(["store-add-builder", "td-builder-0.1.0"])
        .arg(&s0_dir)
        .arg(&store)
        .arg(&db)
        .arg(&seedscan) // Empty: a checked static builder has no startup runtime dependencies.
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn {}: {e}", s0.display()))?;
    if !place.status.success() {
        forward_to_stderr(&place);
        return Err("stage0 store-add-builder failed (see stderr)".to_string());
    }
    let cb = String::from_utf8_lossy(&place.stdout).trim().to_string();
    // The canonical name tracks the ACTIVE store prefix — store-add-builder derives
    // it from store::store_dir() (the SEED-scan dir above is unrelated), so validate
    // against that, not a hardcoded /gnu/store now the default is `/td/store`. The
    // subprocess inherited this process's env, so store_dir() here matches its.
    let store_prefix = format!("{}/", crate::store::store_dir());
    if !(cb.starts_with(&store_prefix) && cb.ends_with("-td-builder-0.1.0")) {
        return Err(format!(
            "store-add-builder gave a malformed path `{cb}' (expected prefix {store_prefix})"
        ));
    }
    let cur = Path::new(&cb)
        .file_name()
        .ok_or_else(|| format!("store-add-builder gave a rootless path `{cb}'"))?
        .to_os_string();
    if !is_exec(&store.join(&cur).join("bin/td-builder")) {
        return Err(format!("stage0 not restored under {}", store.display()));
    }
    unchanged()?;
    std::fs::write(&meta, format!("{fp}\n{cb}\n{how}\n"))
        .map_err(|e| format!("write {}: {e}", meta.display()))?;
    // A shared copy must already have lineage before it can run.
    // Only a fresh bootstrap publishes bytes for other checkouts.
    ensure_builder_lineage(&db, &cb, &fp)?;
    if how == "built" {
        let _ = slot.and_then(|s| s.publish(root, &penv, &s0));
    }
    *source = how;

    // 3. GC stale placements (#309): this slow path just placed the CURRENT
    //    stage0 and store-add-builder rewrote builder.db to reference ONLY it,
    //    so every OTHER *-td-builder-* dir under the store is a placement from
    //    an earlier builder/ fingerprint — unbounded disk on a long-lived warm
    //    runner and a latent hazard for glob-style resolvers (the #293 red).
    //    Safe under the still-held .stage0.lock; best-effort per dir (a failed
    //    rm must never fail the PLACEMENT — the next slow path retries).
    let mut swept = 0u32;
    if let Ok(entries) = std::fs::read_dir(&store) {
        for ent in entries.flatten() {
            let name = ent.file_name();
            if name == cur || !name.to_string_lossy().contains("-td-builder-") {
                continue;
            }
            if !ent.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if std::fs::remove_dir_all(ent.path()).is_ok() {
                swept += 1;
            }
        }
    }
    if swept > 0 {
        eprintln!(
            "stage0-place: swept {swept} stale placement(s) from {} (kept {})",
            store.display(),
            cur.to_string_lossy()
        );
    }
    Ok(cb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn forge_mode_takes_no_check_tool_from_a_placement_memo() {
        crate::forge_manifest::in_both_modes(
            "stage0::tests::forge_mode_takes_no_check_tool_from_a_placement_memo",
            |forge| {
                let planted = || Ok("/td/store/planted".to_string());
                for usage in [Stage0Use::Check, Stage0Use::ColdBaseline] {
                    assert_eq!(check_memo(usage, planted).is_ok(), !forge);
                }
                for usage in [
                    Stage0Use::Placement,
                    Stage0Use::Standalone,
                    Stage0Use::ColdResume,
                ] {
                    assert!(check_memo(usage, planted).is_ok());
                }
                assert_eq!(eval_memo(true, planted).is_ok(), !forge);
                assert!(eval_memo(false, planted).is_ok());
            },
        );
    }

    fn scratch(tag: &str) -> crate::test_temp::TempDir {
        crate::test_temp::TempDir::new(&format!("td-stage0-test-{tag}")).unwrap()
    }

    /// A shebang line naming a POSIX shell that EXISTS here: a dev host's
    /// `/bin/sh`, else `sh` resolved from PATH. The fixture rustc/cc stubs
    /// `provision_rust`/`provision_cc` exec need a real interpreter, so they
    /// run for real rather than exec-failing.
    fn sh_shebang() -> String {
        if Path::new("/bin/sh").exists() {
            return "#!/bin/sh\n".to_string();
        }
        let sh = find_in_path(&std::env::var("PATH").unwrap_or_default(), "sh")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/bin/sh".to_string());
        format!("#!{sh}\n")
    }

    /// Write an executable shell fixture (a fake `cc`/`gcc`) with a shebang that
    /// resolves in this environment (see `sh_shebang`), then PROVE it execs before
    /// handing it to the code under test.
    ///
    /// The proof is not ceremony — see `crate::spawn`, which owns the waiting and
    /// the reason for it: a sibling thread forking while our write fd is open holds
    /// that fd until its own exec, and the file has a writer for exactly that long.
    /// What is particular to HERE is where the failure lands. It surfaces inside
    /// whatever production call the fixture was written for, so it reads as a
    /// resolver bug — `spawn …/rustc: Text file busy` reported as a Broken
    /// toolchain — which is why the wait belongs at the fixture rather than in
    /// `provision_rust`, which would then carry it only for its tests. The probe
    /// argument matches no `case` arm in any fixture body, so running one is inert.
    fn write_exec(p: &Path, body: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("{}{body}", sh_shebang())).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut probe = Command::new(p);
        probe.arg("--td-fixture-probe").stdin(Stdio::null());
        if let Err(e) = crate::spawn::past_a_busy_program(|| probe.output()) {
            assert!(
                !crate::spawn::is_busy(&e),
                "fixture {} never stopped being Text-file-busy",
                p.display()
            );
        }
    }

    fn exec_file(p: &Path) {
        write_exec(p, "");
    }

    fn musl_libc_path(sysroot: &Path) -> PathBuf {
        sysroot
            .join("lib/rustlib")
            .join(MUSL_TARGET)
            .join("lib/self-contained/libc.a")
    }

    fn write_musl_libc(sysroot: &Path) {
        let libc = musl_libc_path(sysroot);
        std::fs::create_dir_all(libc.parent().unwrap()).unwrap();
        std::fs::write(&libc, b"!<arch>\n").unwrap();
    }

    /// A fake `rustup` for the path-2 target-add leg: `which` names `active_rustc`
    /// (whatever the caller wants rustup's active toolchain to be) and `target add`
    /// materializes the musl std under `adds_to`. Splitting the two is what lets a
    /// test assert the add is REFUSED when they disagree.
    fn write_fake_rustup(dir: &Path, active_rustc: &Path, adds_to: &Path) {
        let libc = musl_libc_path(adds_to);
        write_exec(
            &dir.join("rustup"),
            &format!(
                "case \"$1\" in\n  which) echo '{}' ;;\n  target) mkdir -p '{}' && printf \
                 '!<arch>\\n' > '{}' ;;\nesac\n",
                active_rustc.display(),
                libc.parent().unwrap().display(),
                libc.display(),
            ),
        );
    }

    /// Write a fake rust toolchain at `bin/` whose `rustc` answers `--print
    /// sysroot` with `sysroot`, and materialize the [`MUSL_TARGET`]
    /// self-contained `libc.a` under it so [`ensure_musl_target`] passes — the
    /// contract `provision_rust` now enforces (a resolved toolchain MUST ship the
    /// musl static std). `cargo` is a bare stub (never exec'd in resolution).
    fn write_rust_toolchain(bin: &Path, sysroot: &Path) {
        write_exec(
            &bin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                sysroot.display()
            ),
        );
        exec_file(&bin.join("cargo"));
        write_musl_libc(sysroot);
    }

    /// A hermetic resolver env: no homes, an EMPTY search path — so no host
    /// rustup/cc can leak into a test's resolution.
    fn base_env() -> ProvisionEnv {
        ProvisionEnv {
            rust_home: None,
            cc_home: None,
            rust_version: "1.101.0".to_string(),
            search_path: String::new(),
            native_td: false,
            has_usr: false,
            stage0_target: None,
        }
    }

    /// Only a directory inside this checkout's cache, and only on td.
    #[test]
    fn an_updater_target_is_confined_to_the_checkouts_cache() {
        let root = scratch("update-target");
        let tools = root.join(".td-build-cache/update-tools/key");
        let other = root.join("other");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let file = root.join(".td-build-cache/file");
        std::fs::write(&file, "").unwrap();
        let mut env = base_env();
        env.native_td = true;
        let mut named = |env: &mut ProvisionEnv, path: &Path| {
            env.stage0_target = Some(path.to_string_lossy().into_owned());
            update_target(&root, env)
        };
        assert_eq!(
            named(&mut env, &tools),
            Some(std::fs::canonicalize(&tools).unwrap())
        );
        for refused in [
            other.clone(),
            root.join(".td-build-cache"),
            root.join(".td-build-cache/../other"),
            root.join(".td-build-cache/absent"),
            file,
        ] {
            assert_eq!(named(&mut env, &refused), None, "{}", refused.display());
        }
        let link = root.join(".td-build-cache/link");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert_eq!(named(&mut env, &link), None);
        env.native_td = false;
        assert_eq!(named(&mut env, &tools), None);
        env.native_td = true;
        env.stage0_target = None;
        assert_eq!(update_target(&root, &env), None);
    }

    /// The cold gate compares two independent compiles, so only the
    /// `stage0-place` verb may build where the updater did.
    #[test]
    fn only_the_placement_verb_builds_in_the_updaters_target() {
        let source = include_str!("stage0.rs");
        let (source, _) = source.split_once("\nmod tests {").unwrap();
        assert_eq!(source.matches("update_target(root, &penv)").count(), 1);
        assert_eq!(
            source
                .matches("matches!(usage, Stage0Use::Placement)")
                .count(),
            1
        );
        assert_eq!(source.matches("base, Stage0Use::Placement,").count(), 1);
        // Named once here, where it is defined, and by the verb.
        let entry = "stage0_place_command(";
        assert_eq!(source.matches(entry).count(), 1);
        assert_eq!(include_str!("main.rs").matches(entry).count(), 1);
        assert!(!include_str!("crypto_isolated.rs").contains(entry));
    }

    #[test]
    fn native_td_selection_requires_one_exact_system_id() {
        assert!(is_td_system("NAME=td\nID=td\n"));
        assert!(is_td_system("ID=\"td\"\n"));
        assert!(is_td_system("ID='td'\n"));
        for other in [
            "ID_LIKE=td\n",
            "ID=other\n",
            "ID=td\nID=other\n",
            "ID=td-extra\n",
        ] {
            assert!(!is_td_system(other));
        }
    }

    #[test]
    fn host_facts_are_os_release_and_any_usr_under_the_root() {
        let root = scratch("host-facts");
        let facts = |native_td, has_usr| HostFacts { native_td, has_usr };
        // No os-release reads as another system, as before.
        assert_eq!(HostFacts::under(&root), facts(false, false));
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/os-release"), "NAME=td\nID=td\n").unwrap();
        assert_eq!(HostFacts::under(&root), facts(true, false));
        // A /usr of any type counts, a dangling link among them.
        std::os::unix::fs::symlink("nowhere", root.join("usr")).unwrap();
        assert_eq!(HostFacts::under(&root), facts(true, true));
        std::fs::remove_file(root.join("usr")).unwrap();
        std::fs::write(root.join("usr"), b"").unwrap();
        assert_eq!(HostFacts::under(&root), facts(true, true));
        std::fs::remove_file(root.join("usr")).unwrap();
        std::fs::create_dir(root.join("usr")).unwrap();
        assert_eq!(HostFacts::under(&root), facts(true, true));
        std::fs::write(root.join("etc/os-release"), "ID=debian\n").unwrap();
        assert_eq!(HostFacts::under(&root), facts(false, true));
        std::fs::remove_file(root.join("etc/os-release")).unwrap();
        assert_eq!(HostFacts::under(&root), facts(false, true));
    }

    #[test]
    fn only_a_td_system_with_a_usr_is_refused() {
        for (native_td, has_usr, refused) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let why = HostFacts { native_td, has_usr }.runtime_refusal();
            assert_eq!(why.is_some(), refused, "{native_td} {has_usr}");
            if let Some(why) = why {
                assert!(why.contains("/usr") && why.contains("Trust zones"), "{why}");
            }
        }
    }

    #[test]
    fn provisioning_refuses_a_td_system_with_a_usr() {
        let (root, mut env) = native_fixture("native-td-runtime-usr");
        assert_eq!(provision_rust(&env).unwrap(), env.search_path);
        assert_eq!(provision_cc(&env).unwrap(), env.search_path);
        assert_eq!(provision_c_compiler(&env).unwrap(), env.search_path);
        env.has_usr = true;
        let refused = |result: Result<String, ProvisionErr>| matches!(result, Err(ProvisionErr::Broken(why)) if why.contains("Flathub runtime"));
        assert!(refused(provision_rust(&env)));
        assert!(refused(provision_cc(&env)));
        assert!(refused(provision_c_compiler(&env)));
        // A named toolchain is no way around it.
        let home = root.join("toolchain").to_string_lossy().into_owned();
        env.rust_home = Some(home.clone());
        env.cc_home = Some(home);
        assert!(refused(provision_rust(&env)));
        assert!(refused(provision_cc(&env)));
        // Off td a /usr is the host's own.
        env.native_td = false;
        assert!(!refused(provision_cc(&env)));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn native_fixture(tag: &str) -> (crate::test_temp::TempDir, ProvisionEnv) {
        let root = scratch(tag);
        let bin = root.join("toolchain/bin");
        let sysroot = root.join("toolchain");
        write_exec(
            &bin.join("rustc"),
            &format!(
                "case \"$1\" in --print) echo '{}' ;; -vV) echo 'host: {GNU_TARGET}' ;; esac\n",
                sysroot.display()
            ),
        );
        exec_file(&bin.join("cargo"));
        exec_file(&bin.join("cc"));
        let lib = sysroot.join("lib/rustlib").join(GNU_TARGET).join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("libstd-fixture.rlib"), b"!<arch>\n").unwrap();
        let mut env = base_env();
        env.native_td = true;
        env.search_path = bin.to_string_lossy().into_owned();
        (root, env)
    }

    #[test]
    fn td_uses_installed_gnu_std_without_adding_a_musl_target() {
        let (root, mut env) = native_fixture("native-td-resolve");
        assert_eq!(provision_rust(&env).unwrap(), env.search_path);
        assert!(!musl_libc_path(&root.join("toolchain")).exists());
        env.rust_home = Some(root.join("toolchain").to_string_lossy().into_owned());
        assert_eq!(provision_rust(&env).unwrap(), env.search_path);
        std::fs::remove_file(
            root.join("toolchain/lib/rustlib")
                .join(GNU_TARGET)
                .join("lib/libstd-fixture.rlib"),
        )
        .unwrap();
        assert!(matches!(provision_rust(&env), Err(ProvisionErr::Broken(_))));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn td_refuses_a_compiler_for_another_host_target() {
        let (root, env) = native_fixture("native-td-wrong-target");
        write_exec(&root.join("toolchain/bin/rustc"), &format!(
            "case \"$1\" in --print) echo '{}' ;; -vV) echo 'host: aarch64-unknown-linux-gnu' ;; esac\n",
            root.join("toolchain").display()
        ));
        assert!(matches!(provision_rust(&env), Err(ProvisionErr::Broken(_))));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn td_does_not_download_a_replacement_toolchain_when_missing() {
        let root = scratch("native-no-rust");
        let marker = root.join("called");
        write_exec(
            &root.join("rustup"),
            &format!(
                "case \"$1\" in --td-fixture-probe) ;; *) echo called > '{}' ;; esac\n",
                marker.display()
            ),
        );
        let mut env = base_env();
        env.native_td = true;
        env.search_path = root.to_string_lossy().into_owned();
        assert!(matches!(
            provision_rust(&env),
            Err(ProvisionErr::Unavailable(_))
        ));
        assert!(!marker.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_shared_configuration_names_td_s_own_linker_variable() {
        let mut cargo = Command::new("cargo");
        td_engine::native_cache::configure(&mut cargo, Path::new("/bin/cc")).unwrap();
        let set = |name: &str| {
            let (_, value) = cargo.get_envs().find(|(key, _)| *key == name).unwrap();
            value.unwrap().to_str().unwrap().to_string()
        };
        assert_eq!(set(&target_linker_var(GNU_TARGET)), "/bin/cc");
        let mut env = base_env();
        env.native_td = true;
        let flags = control_plane_flags(&env, Path::new("/bin/cc")).unwrap();
        assert_eq!(set("CARGO_ENCODED_RUSTFLAGS"), flags);
        assert_eq!(set("CARGO_PROFILE_RELEASE_LTO"), "off");
        assert_eq!(set("RUSTC_WRAPPER"), "");
        assert_eq!(set("RUSTC_WORKSPACE_WRAPPER"), "");
    }

    #[test]
    fn native_flags_pin_the_linker_without_splitting_spaces() {
        let mut env = base_env();
        env.native_td = true;
        let flags = control_plane_flags(&env, Path::new("/declared path/bin/cc")).unwrap();
        assert_eq!(control_plane_target(&env), GNU_TARGET);
        assert!(flags
            .split('\u{1f}')
            .any(|arg| arg == "-Clinker=/declared path/bin/cc"));
        assert!(control_plane_flags(&env, Path::new("/bad\u{1f}path")).is_err());
        assert!(!flags.contains("rust-lld"));
    }

    #[test]
    fn evaluator_cargo_failure_cannot_become_a_provisioning_skip() {
        let (root, env) = native_fixture("native-td-cargo-failure");
        write_exec(
            &root.join("toolchain/bin/cargo"),
            &format!(
                "case \"$1\" in build|test) echo '{}'; exit 69 ;; esac\n",
                td_engine::exit::UNPROVISIONED_SENTINEL
            ),
        );
        let error = build_recipe_eval(&root, &root, &env).unwrap_err();
        assert!(error.contains("Cargo build failed"), "{error}");
        assert!(!error.starts_with(td_engine::exit::UNPROVISIONED_TAG));
        let error = evaluator_cargo(&root, &root, &env, false).unwrap_err();
        assert!(error.contains("Cargo test failed"), "{error}");
        assert!(!error.starts_with(td_engine::exit::UNPROVISIONED_TAG));
        write_exec(
            &root.join("toolchain/bin/cargo"),
            "echo 'test result: ok. 0 passed; 0 failed'",
        );
        assert!(evaluator_cargo(&root, &root, &env, false)
            .unwrap_err()
            .contains("no passing tests"));
        let missing = build_recipe_eval(&root, &root, &base_env()).unwrap_err();
        assert!(missing.starts_with(td_engine::exit::UNPROVISIONED_TAG));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Both streams of it, for the forge's manifest.
    #[test]
    fn a_forge_run_keeps_what_a_control_plane_build_said() {
        const CHILD: &str = "TD_TEST_FORGE_PROVISION";
        if std::env::var_os(CHILD).is_some() {
            let (root, env) = native_fixture("forge-provision-said");
            write_exec(
                &root.join("toolchain/bin/cargo"),
                "echo \"error: $1\" >&2; echo 'test a ... FAILED'; exit 101\n",
            );
            let said = |action| format!("error: {action}\ntest a ... FAILED\n").into_bytes();
            assert!(build_recipe_eval(&root, &root, &env).is_err());
            assert_eq!(take_failure(), said("build"));
            assert!(evaluator_cargo(&root, &root, &env, false).is_err());
            assert_eq!(take_failure(), said("test"));
            let out = root.join("out");
            assert!(bootstrap_stage0(&root, &env, &out, false, None).is_err());
            assert_eq!(take_failure(), said("build"));
            assert!(take_failure().is_empty());
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stage0::tests::a_forge_run_keeps_what_a_control_plane_build_said",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TD_CHECK_FORGE_LIVE_LOG", "1")
            .env(td_engine::exit::CHECK_FORGE_ENV, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{output:?}"
        );
    }

    // Pin the exact `\x1f`-field layout of the encoded musl rustflags (review PR
    // #534, P3): every host-side control-plane build site sets CARGO_ENCODED_RUSTFLAGS
    // (highest precedence — the only form the guix cargo wrapper cannot outrank), and
    // cargo parses one rustc argument per field, so a refactor that merged `-C` with
    // its value (or a space-joined form) would silently mis-apply the static flags.
    // The flags carry NO `-L` (musl's self-contained libc.a is resolved from rust-std,
    // not a glibc:static search dir) and NO external linker (`rust-lld` from rustc's
    // own sysroot links the MUSL_TARGET binary).
    #[test]
    fn musl_static_encoded_rustflags_uses_one_rustc_arg_per_unit_separator_field() {
        let enc = musl_static_encoded_rustflags();
        assert_eq!(
            enc.split('\u{1f}').collect::<Vec<_>>(),
            vec![
                "-C",
                "target-feature=+crt-static",
                "-C",
                "linker=rust-lld",
                "-C",
                "linker-flavor=ld.lld",
            ]
        );
        assert!(!enc.contains(' '), "no field may be space-joined");
    }

    // ensure_musl_target gates a resolved toolchain on the MUSL_TARGET self-
    // contained libc.a actually being present under the rustc sysroot — a clear
    // upfront error rather than a cryptic deep link failure (re #469).
    #[test]
    fn ensure_musl_target_requires_the_self_contained_libc_a() {
        let d = scratch("ensure-musl");
        let bin = d.join("rust/bin");
        let sysroot = d.join("rust");
        // A rustc reporting a sysroot that HAS the musl libc.a passes.
        write_rust_toolchain(&bin, &sysroot);
        assert!(ensure_musl_target(&bin.to_string_lossy()).is_ok());
        // Remove the libc.a → the same toolchain now reds with guidance, and the
        // failure is discriminated as MISSING: that is the only one path 2 may
        // answer with a host-mutating `rustup target add`.
        std::fs::remove_file(musl_libc_path(&sysroot)).unwrap();
        let err = ensure_musl_target(&bin.to_string_lossy()).unwrap_err();
        assert!(matches!(&err, MuslErr::Missing(m) if m.contains(MUSL_TARGET)));
        // A rustc that cannot answer `--print sysroot` at all is a DIFFERENT fault:
        // nothing diagnosed a target as missing, so nothing may be installed.
        write_exec(&bin.join("rustc"), "exit 1\n");
        assert!(matches!(
            ensure_musl_target(&bin.to_string_lossy()).unwrap_err(),
            MuslErr::Undiagnosed(_)
        ));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The other half of the same rule, and the one that reaches the path-2 match
    /// arm: the sysroot resolves fine, but the `libc.a` path is occupied by something
    /// that is not a file. Nothing was diagnosed as ABSENT, so nothing may be
    /// installed — `rustup target add` would not fix a directory sitting there.
    #[test]
    fn an_undiagnosable_libc_a_never_reaches_rustup() {
        let d = scratch("musl-undiagnosable");
        let toolchain = d.join("toolchain");
        let rbin = toolchain.join("bin");
        write_exec(
            &rbin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&rbin.join("cargo"));
        // A DIRECTORY where the libc.a belongs.
        std::fs::create_dir_all(musl_libc_path(&toolchain)).unwrap();
        let rustup = d.join("rustup");
        write_fake_rustup(&rustup, &rbin.join("rustc"), &toolchain);
        let mut env = base_env();
        env.search_path = format!("{}:{}", rbin.display(), rustup.display());
        let err = provision_rust(&env).unwrap_err();
        assert!(
            matches!(&err, ProvisionErr::Broken(m) if m.contains("not a file")),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A shim that cannot resolve a toolchain fails `--print sysroot`, and answering
    /// THAT by installing a musl target would be a host mutation in response to an
    /// unrelated fault. Refused before the musl question is even asked.
    #[test]
    fn a_sysroot_failure_never_reaches_rustup() {
        let d = scratch("musl-sysroot-fault");
        let rbin = d.join("bin");
        write_exec(&rbin.join("rustc"), "exit 1\n");
        exec_file(&rbin.join("cargo"));
        // A rustup that WOULD add the target if it were ever asked.
        let rustup = d.join("rustup");
        write_fake_rustup(&rustup, &rbin.join("rustc"), &d.join("toolchain"));
        let mut env = base_env();
        env.search_path = format!("{}:{}", rbin.display(), rustup.display());
        assert!(matches!(
            provision_rust(&env).unwrap_err(),
            ProvisionErr::Broken(_)
        ));
        assert!(
            !musl_libc_path(&d.join("toolchain")).exists(),
            "a sysroot failure triggered a target install"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn provision_resolves_the_provided_toolchain_first_and_reds_an_unusable_one() {
        let d = scratch("provided");
        // A musl-capable fake rust toolchain (rustc answers --print sysroot; the
        // MUSL_TARGET libc.a is present) — provision_rust now enforces that.
        write_rust_toolchain(&d.join("rust/bin"), &d.join("rust"));
        exec_file(&d.join("cc/bin/gcc"));
        let mut env = base_env();
        env.rust_home = Some(d.join("rust").to_string_lossy().into_owned());
        env.cc_home = Some(d.join("cc").to_string_lossy().into_owned());
        assert_eq!(
            provision_rust(&env).unwrap(),
            format!("{}/bin", d.join("rust").display())
        );
        assert_eq!(
            provision_cc(&env).unwrap(),
            format!("{}/bin", d.join("cc").display())
        );
        // A PROVIDED-but-unusable home is a BROKEN error (the operator asked for
        // it) — a hard RED, not a silent fallthrough and not a tolerated skip.
        env.rust_home = Some(d.join("empty").to_string_lossy().into_owned());
        env.cc_home = env.rust_home.clone();
        assert!(
            matches!(provision_rust(&env).unwrap_err(), ProvisionErr::Broken(m) if m.contains("TD_RUST_HOME"))
        );
        assert!(
            matches!(provision_cc(&env).unwrap_err(), ProvisionErr::Broken(m) if m.contains("TD_CC_HOME"))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn provision_rust_rejects_a_provided_toolchain_without_the_musl_std() {
        // A resolvable rustc+cargo whose sysroot LACKS the MUSL_TARGET libc.a is
        // rejected up front (guix-free: the static libc comes from rust-std-musl,
        // not a glibc:static pin), pointing the operator at `rustup target add`.
        let d = scratch("no-musl");
        let bin = d.join("rust/bin");
        // rustc reports a sysroot, but we do NOT create the self-contained libc.a.
        write_exec(
            &bin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                d.join("rust").display()
            ),
        );
        exec_file(&bin.join("cargo"));
        let mut env = base_env();
        env.rust_home = Some(d.join("rust").to_string_lossy().into_owned());
        // A resolved toolchain missing the musl std is BROKEN (RED), not absent.
        let err = provision_rust(&env).unwrap_err();
        assert!(
            matches!(&err, ProvisionErr::Broken(m) if m.contains(MUSL_TARGET)),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn host_cc_alias_keeps_binutils_from_the_parent_path() {
        let owned = crate::test_temp::TempDir::new("host-cc-alias").unwrap();
        let local = owned.path().join("local");
        let tools = owned.path().join("tools");
        std::fs::create_dir(&local).unwrap();
        exec_file(&tools.join("gcc"));
        exec_file(&tools.join("ar"));
        std::os::unix::fs::symlink(tools.join("gcc"), local.join("cc")).unwrap();
        let mut env = base_env();
        env.search_path = format!("{}:{}", local.display(), tools.display());
        let path = provision_cc(&env).unwrap();
        assert_eq!(host_cc(&path), Some(tools.join("gcc")));
        assert_eq!(find_in_path(&path, "ar"), Some(tools.join("ar")));
    }

    #[test]
    fn host_cc_keeps_a_distinct_compiler_and_handles_gcc_only() {
        let owned = crate::test_temp::TempDir::new("host-cc-selection").unwrap();
        let local = owned.path().join("local");
        let tools = owned.path().join("tools");
        exec_file(&local.join("cc"));
        exec_file(&tools.join("gcc"));
        let path = format!("{}:{}", local.display(), tools.display());
        assert_eq!(host_cc(&path), Some(local.join("cc")));
        assert_eq!(host_cc(&tools.to_string_lossy()), Some(tools.join("gcc")));
        assert_eq!(host_cc(&local.to_string_lossy()), Some(local.join("cc")));
        assert_eq!(host_cc(""), None);
    }

    #[test]
    fn host_cc_keeps_basename_dispatchers_and_clang_aliases() {
        let owned = crate::test_temp::TempDir::new("host-cc-dispatch").unwrap();
        let tools = owned.path().join("tools");
        for name in ["ccache", "clang"] {
            let aliases = owned.path().join(name);
            std::fs::create_dir(&aliases).unwrap();
            exec_file(&tools.join(name));
            for alias in ["cc", "gcc"] {
                std::os::unix::fs::symlink(tools.join(name), aliases.join(alias)).unwrap();
            }
            assert_eq!(
                host_cc(&aliases.to_string_lossy()),
                Some(aliases.join("cc"))
            );
        }
    }

    #[test]
    fn host_cc_preserves_profile_paths_and_explicit_toolchain_isolation() {
        let owned = crate::test_temp::TempDir::new("host-cc-profile").unwrap();
        let tools = owned.path().join("tools");
        let profile = owned.path().join("profile/bin");
        let local = owned.path().join("local");
        exec_file(&tools.join("gcc"));
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir(&local).unwrap();
        std::os::unix::fs::symlink(tools.join("gcc"), profile.join("gcc")).unwrap();
        std::os::unix::fs::symlink(profile.join("gcc"), local.join("cc")).unwrap();
        let mut env = base_env();
        env.search_path = format!("{}:{}", local.display(), profile.display());
        assert_eq!(
            host_cc(&provision_cc(&env).unwrap()),
            Some(profile.join("gcc"))
        );
        let explicit = owned.path().join("explicit");
        exec_file(&explicit.join("bin/cc"));
        env.cc_home = Some(explicit.to_string_lossy().into_owned());
        assert_eq!(
            host_cc(&provision_cc(&env).unwrap()),
            Some(explicit.join("bin/cc"))
        );
    }

    #[test]
    fn provision_falls_back_to_path_then_reds_with_guidance() {
        let d = scratch("path");
        // The PATH leg: rustc+cargo (musl-capable) on the search path resolve to
        // their bin dir — the primary guix-free resolution (no /gnu/store pin).
        let rbin = d.join("toolchain/bin");
        write_rust_toolchain(&rbin, &d.join("toolchain"));
        let mut env = base_env();
        env.search_path = rbin.to_string_lossy().into_owned();
        assert_eq!(provision_rust(&env).unwrap(), rbin.to_string_lossy());

        // An EMPTY search path (no rustc/cargo/rustup) is UNAVAILABLE — the
        // EXIT_UNPROVISIONED (69) arm at the verb, distinct from
        // a Broken resolved toolchain.
        let env2 = base_env();
        assert!(
            matches!(provision_rust(&env2).unwrap_err(), ProvisionErr::Unavailable(m) if m.contains("no Rust toolchain"))
        );
        assert!(
            matches!(provision_cc(&env2).unwrap_err(), ProvisionErr::Unavailable(m) if m.contains("no C toolchain"))
        );

        // System cc leg: a cc on the search path resolves to its bin dir.
        let sysd = d.join("sysbin");
        exec_file(&sysd.join("cc"));
        let mut env3 = base_env();
        env3.search_path = sysd.to_string_lossy().into_owned();
        assert_eq!(provision_cc(&env3).unwrap(), sysd.to_string_lossy());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_td_link_cc_links_but_compiles_no_c() {
        let d = scratch("td-link-cc");
        let bin = d.join("bin");
        exec_file(&d.join("store/td-link/bin/td-link"));
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(d.join("store/td-link/bin/td-link"), bin.join("cc")).unwrap();
        let mut env = base_env();
        env.search_path = bin.to_string_lossy().into_owned();
        // Still the linker every Rust build resolves...
        assert_eq!(provision_cc(&env).unwrap(), env.search_path);
        // ...but no C compiler.
        assert!(
            matches!(provision_c_compiler(&env).unwrap_err(), ProvisionErr::Unavailable(m) if m.contains("td-link"))
        );
        // A gcc beside it compiles.
        exec_file(&bin.join("gcc"));
        assert_eq!(provision_c_compiler(&env).unwrap(), env.search_path);
        assert_eq!(host_c_compiler(&env.search_path), Some(bin.join("gcc")));
        std::fs::remove_file(bin.join("gcc")).unwrap();
        // A named toolchain whose cc is td-link is broken, not absent.
        env.cc_home = Some(d.to_string_lossy().into_owned());
        assert!(
            matches!(provision_c_compiler(&env).unwrap_err(), ProvisionErr::Broken(m) if m.contains("TD_CC_HOME"))
        );
        env.cc_home = None;
        // Any other cc compiles C.
        let other = d.join("other");
        exec_file(&other.join("cc"));
        env.search_path = other.to_string_lossy().into_owned();
        assert_eq!(provision_c_compiler(&env).unwrap(), env.search_path);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A `rustc` on PATH is usually a rustup SHIM, and `bootstrap_stage0` runs cargo
    /// with a CLEARED environment where a shim finds neither a rustup home nor a
    /// default toolchain and exits before cargo starts. Resolution must hand back the
    /// toolchain the shim stands for, not the shim dir.
    #[test]
    fn a_shim_on_path_resolves_to_the_toolchain_it_stands_for() {
        let d = scratch("shim");
        let toolchain = d.join("toolchain");
        write_rust_toolchain(&toolchain.join("bin"), &toolchain);
        let shim = d.join("shim");
        write_exec(
            &shim.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&shim.join("cargo"));
        let mut env = base_env();
        env.search_path = shim.to_string_lossy().into_owned();
        assert_eq!(
            provision_rust(&env).unwrap(),
            toolchain.join("bin").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Being a shim is a property of the BINARIES, not of how they were found, so an
    /// explicitly PROVIDED home gets the same rewrite: `TD_RUST_HOME=~/.cargo` is a
    /// plausible reading of "the rust home", and it used to pass the bin/rustc +
    /// bin/cargo check and then fail deep in the cleared-env build.
    #[test]
    fn a_provided_home_that_is_a_shim_dir_resolves_too() {
        let d = scratch("provided-shim");
        let toolchain = d.join("toolchain");
        write_rust_toolchain(&toolchain.join("bin"), &toolchain);
        let home = d.join("cargo");
        write_exec(
            &home.join("bin/rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&home.join("bin/cargo"));
        let mut env = base_env();
        env.rust_home = Some(home.to_string_lossy().into_owned());
        assert_eq!(
            provision_rust(&env).unwrap(),
            toolchain.join("bin").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The shim rewrite is a PREFERENCE, not a requirement: a toolchain whose sysroot
    /// ships no `bin/` (a distro or guix rust) must keep the PATH dirs it resolved to
    /// rather than be pointed at a directory holding no toolchain at all.
    #[test]
    fn a_sysroot_without_rustc_and_cargo_keeps_the_path_dirs() {
        let d = scratch("nobin");
        let rbin = d.join("bin");
        let sysroot = d.join("sysroot");
        write_exec(
            &rbin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                sysroot.display()
            ),
        );
        exec_file(&rbin.join("cargo"));
        write_musl_libc(&sysroot);
        let mut env = base_env();
        env.search_path = rbin.to_string_lossy().into_owned();
        assert_eq!(provision_rust(&env).unwrap(), rbin.to_string_lossy());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Resolution path 3 already `rustup target add`s the musl std for a toolchain
    /// rustup INSTALLS. A host that brought its own rustup toolchain takes path 2, and
    /// used to be told to run that identical command by hand — the difference between
    /// a stock rustup host building out of the box and one that stops.
    #[test]
    fn a_missing_musl_std_is_added_through_rustup_rather_than_refused() {
        let d = scratch("musl-add");
        let toolchain = d.join("toolchain");
        let rbin = toolchain.join("bin");
        write_exec(
            &rbin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&rbin.join("cargo"));
        let libc = musl_libc_path(&toolchain);
        let rustup = d.join("rustup");
        write_fake_rustup(&rustup, &rbin.join("rustc"), &toolchain);
        let mut env = base_env();
        env.search_path = format!("{}:{}", rbin.display(), rustup.display());
        assert_eq!(provision_rust(&env).unwrap(), rbin.to_string_lossy());
        assert!(libc.is_file(), "the musl std was not added");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// rustup answers `which` out of `$HOME` while the sysroot answer comes from
    /// rustc, and those two spellings of one toolchain need not match as TEXT: this
    /// repo's own host reaches it as both /home/timmy/… and /var/home/timmy/…
    /// because /home is a symlink. A lexical compare refuses the add on exactly the
    /// stock rustup host it exists for.
    #[test]
    fn a_symlinked_home_is_still_the_same_toolchain() {
        let d = scratch("musl-symlink");
        let toolchain = d.join("real/toolchain");
        let rbin = toolchain.join("bin");
        write_exec(
            &rbin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&rbin.join("cargo"));
        // rustup names the SAME rustc through a symlinked parent.
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let rustup = d.join("rustup");
        write_fake_rustup(&rustup, &d.join("link/toolchain/bin/rustc"), &toolchain);
        let mut env = base_env();
        env.search_path = format!("{}:{}", rbin.display(), rustup.display());
        assert_eq!(provision_rust(&env).unwrap(), rbin.to_string_lossy());
        assert!(
            musl_libc_path(&toolchain).is_file(),
            "the musl std was not added"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `rustup target add` acts on the ACTIVE toolchain. When that is not the one
    /// resolved off PATH, the std would land where this build never looks — so the
    /// add is refused and the original missing-std error stands.
    #[test]
    fn the_target_is_never_added_to_a_toolchain_this_build_will_not_use() {
        let d = scratch("musl-elsewhere");
        let toolchain = d.join("toolchain");
        let rbin = toolchain.join("bin");
        write_exec(
            &rbin.join("rustc"),
            &format!(
                "case \"$*\" in *'--print sysroot'*) echo '{}' ;; esac\n",
                toolchain.display()
            ),
        );
        exec_file(&rbin.join("cargo"));
        let libc = musl_libc_path(&toolchain);
        // rustup's active rustc is a DIFFERENT toolchain's; adding there is useless.
        // It must EXIST, or the refusal would come from an unresolvable path instead
        // of from two real toolchains disagreeing.
        let other = d.join("other/bin/rustc");
        exec_file(&other);
        let rustup = d.join("rustup");
        write_fake_rustup(&rustup, &other, &toolchain);
        let mut env = base_env();
        env.search_path = format!("{}:{}", rbin.display(), rustup.display());
        let err = provision_rust(&env).unwrap_err();
        assert!(
            matches!(&err, ProvisionErr::Broken(m) if m.contains(MUSL_TARGET)),
            "unexpected error: {err}"
        );
        assert!(
            !libc.is_file(),
            "the musl std was added to the wrong toolchain"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stage0_memo_reuses_only_a_matching_intact_placement() {
        let d = scratch("memo");
        let base = d.join("s0");
        let store = base.join("store");
        let db = base.join("builder.db");
        let meta = base.join(".stage0-meta");
        let cb = "/gnu/store/abc123-td-builder-0.1.0";
        exec_file(&store.join("abc123-td-builder-0.1.0/bin/td-builder"));
        std::fs::write(&db, "x").unwrap();
        std::fs::write(&meta, format!("fp1\n{cb}\n")).unwrap();
        assert_eq!(
            stage0_memo_hit(&meta, "fp1", &store, &db, Stage0Use::Check),
            Ok(cb.to_string())
        );
        let cold = || stage0_memo_hit(&meta, "fp1", &store, &db, Stage0Use::ColdBaseline);
        assert!(cold().is_err(), "missing origin");
        std::fs::write(&meta, format!("fp1\n{cb}\nshared\n")).unwrap();
        assert!(cold().is_err());
        assert!(stage0_memo_hit(&meta, "fp1", &store, &db, Stage0Use::Check).is_ok());
        for origin in ["resumed", "update"] {
            std::fs::write(&meta, format!("fp1\n{cb}\n{origin}\n")).unwrap();
            assert!(cold().is_err(), "{origin}");
            let placed = stage0_memo_hit(&meta, "fp1", &store, &db, Stage0Use::Placement);
            assert_eq!(placed.unwrap(), cb);
        }
        std::fs::write(&meta, format!("fp1\n{cb}\nbuilt\n")).unwrap();
        assert_eq!(cold().unwrap(), cb);
        // A CHANGED builder-source fingerprint must rebuild — and SAY so. A miss
        // costs a compile, which in the loop sandbox is impossible, so the reason
        // is what tells the reader this was reuse and not a missing toolchain.
        let moved = stage0_memo_hit(&meta, "fp2", &store, &db, Stage0Use::Check).unwrap_err();
        assert!(moved.contains("fingerprint moved"), "{moved}");
        // A memo whose placement bytes are gone must rebuild, not be trusted.
        std::fs::remove_dir_all(store.join("abc123-td-builder-0.1.0")).unwrap();
        let gone = stage0_memo_hit(&meta, "fp1", &store, &db, Stage0Use::Check).unwrap_err();
        assert!(gone.contains("is missing"), "{gone}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A tree holding one file under each builder fingerprint root.
    pub(super) fn builder_fp_fixture(tag: &str) -> crate::test_temp::TempDir {
        let d = scratch(tag);
        for rel in td_engine::builder_inputs::roots() {
            let file = if rel.ends_with("/src") {
                d.join(rel).join("lib.rs")
            } else {
                d.join(rel)
            };
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "old source").unwrap();
        }
        d
    }

    #[test]
    fn shared_reviewer_source_invalidates_builder_placement() {
        let d = builder_fp_fixture("builder-reviewer-fingerprint");
        let before = builder_source_fingerprint(&d).unwrap();
        std::fs::write(d.join("td-review/src/reviewer.rs"), "new rules").unwrap();
        assert_ne!(before, builder_source_fingerprint(&d).unwrap());
    }

    #[test]
    fn shared_calendar_source_invalidates_builder_placement() {
        let d = builder_fp_fixture("builder-calendar-fingerprint");
        let before = builder_source_fingerprint(&d).unwrap();
        std::fs::write(d.join("td-calendar/src/gregorian.rs"), "new calendar").unwrap();
        assert_ne!(before, builder_source_fingerprint(&d).unwrap());
    }

    /// The Debian root's lock, which build_root.rs compiles in, moves the
    /// placement's fingerprint: a re-pin re-places the builder.
    #[test]
    fn the_build_root_lock_invalidates_builder_placement() {
        let d = builder_fp_fixture("builder-lock-fingerprint");
        let before = builder_source_fingerprint(&d).unwrap();
        std::fs::write(d.join("recipes/src/debian-root.lock"), "tree new\n").unwrap();
        assert_ne!(before, builder_source_fingerprint(&d).unwrap());
    }

    /// Every embed in `text`'s production code (its comments cut and its
    /// `#[cfg(test)]` modules blanked, wherever they sit), read through
    /// embed_scan as the evaluator's scan reads them: the repo-relative
    /// path of each literal, and an error for one that does not resolve or
    /// a composed one.
    fn production_embeds(repo: &Path, file: &Path, text: &str) -> Vec<Result<String, String>> {
        use td_engine::embed_scan::{
            embed_literals, has_computed_embed_beyond_out_dir, production_code,
        };
        let code = production_code(text);
        let mut out: Vec<Result<String, String>> = embed_literals(&code)
            .into_iter()
            .map(|(_, p)| {
                let joined = file.parent().unwrap().join(&p);
                std::fs::canonicalize(&joined)
                    .map(|path| {
                        path.strip_prefix(repo)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .map_err(|e| format!("{}: {p} does not resolve: {e}", file.display()))
            })
            .collect();
        if has_computed_embed_beyond_out_dir(&code) {
            out.push(Err(format!("{}: composed embed", file.display())));
        }
        out
    }

    /// Every file builder/src or engine/src embeds outside its test modules
    /// (`include_str!`, `include_bytes!`, `include!` or `#[path]`, in any
    /// delimiter and however wrapped) lies under a fingerprint root; a
    /// composed embed there fails closed, since its input cannot be named.
    /// A new production embed must join the builder inputs, and
    /// `engine_set::INCLUDED` if an engine source has it: the build script
    /// walks only the two source trees. A file mounted from outside them is
    /// held to the same, and may declare no module in a file of its own,
    /// which no root would name.
    #[test]
    fn every_builder_embed_is_fingerprinted() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let repo = std::fs::canonicalize(repo).unwrap();
        let scan: Vec<String> = ["builder/src", "engine/src"]
            .iter()
            .map(|p| repo.join(p).to_string_lossy().into_owned())
            .collect();
        let mut missing = Vec::new();
        let mut found = Vec::new();
        let mut included = std::collections::BTreeSet::new();
        // Each file, and whether only what is not the engine's compiles it.
        let mut files: Vec<(std::path::PathBuf, bool)> = crate::regular_files_under(&scan)
            .unwrap()
            .into_iter()
            .filter(|file| file.extension().is_some_and(|e| e == "rs"))
            .map(|file| {
                let rel = file.strip_prefix(repo.join("builder/src"));
                let host_only =
                    rel.is_ok_and(|rel| crate::engine_set::is_host_only(rel.to_str().unwrap()));
                (file, host_only)
            })
            .collect();
        let walked = files.len();
        let mut next = 0;
        while let Some((file, host_only)) = files.get(next).cloned() {
            let text = std::fs::read_to_string(&file).unwrap();
            let code = td_engine::embed_scan::production_code(&text);
            if next >= walked && td_engine::embed_scan::has_unresolved_modules(&code) {
                missing.push(format!("{}: a module in a file of its own", file.display()));
            }
            next += 1;
            for (at, path) in td_engine::embed_scan::code_embed_literals(&code) {
                let compiled = ["include!", "#[path"]
                    .iter()
                    .any(|m| code[at..].starts_with(m));
                let Ok(mounted) = std::fs::canonicalize(file.parent().unwrap().join(path)) else {
                    continue;
                };
                let known = |(file, host): &(std::path::PathBuf, bool)| {
                    *file == mounted && (!host || host_only)
                };
                if compiled && !files.iter().any(known) {
                    files.push((mounted, host_only));
                }
            }
            for embed in production_embeds(&repo, &file, &text) {
                match embed {
                    Ok(rel) => {
                        let walked = ["builder/src/", "engine/src/"];
                        if !host_only && !walked.iter().any(|dir| rel.starts_with(dir)) {
                            included.insert(rel.clone());
                        }
                        let covered = td_engine::builder_inputs::roots()
                            .any(|root| rel == root || rel.starts_with(&format!("{root}/")));
                        if !covered {
                            missing.push(format!("{}: {rel}", file.display()));
                        }
                        found.push(rel);
                    }
                    Err(composed) => missing.push(composed),
                }
            }
        }
        assert!(missing.is_empty(), "embeds outside the roots: {missing:?}");
        assert_eq!(
            included,
            crate::engine_set::INCLUDED
                .iter()
                .map(|rel| rel.to_string())
                .collect(),
            "engine_set::INCLUDED is what the engine includes from elsewhere"
        );
        // The scan sees the embeds it guards.
        for want in ["recipes/src/debian-root.lock", "seed/seed-digests.txt"] {
            assert!(
                found.iter().any(|f| f == want),
                "{want} not found: {found:?}"
            );
        }
    }

    /// The guard reads embeds as embed_scan does: wrapped by rustfmt, in
    /// any delimiter, raw, and in production code that follows a test
    /// module, while the test module's own embeds and prose are skipped and
    /// a composed path fails closed.
    #[test]
    fn production_embeds_follow_wrapping_delimiters_and_code_after_tests() {
        let d = scratch("production-embeds");
        for name in ["a.txt", "b.txt", "c.txt", "t.txt"] {
            std::fs::write(d.join(name), name).unwrap();
        }
        let file = d.join("x.rs");
        let text = "const A: &str = include_str!(\n    \"a.txt\"\n);\n\
                    #[cfg(test)]\nmod tests {\n    const T: &str = include_str!(\"t.txt\");\n}\n\
                    const B: &[u8] = include_bytes!{ r#\"b.txt\"# };\n\
                    const C: &str = include_str![\"c.txt\"];\n\
                    // `include_str!`'d into the recipe\n";
        let d = std::fs::canonicalize(&d).unwrap();
        let mut got: Vec<String> = production_embeds(&d, &d.join("x.rs"), text)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        got.sort();
        assert_eq!(got, ["a.txt", "b.txt", "c.txt"]);
        let composed = "const C: &str = include_str!(concat!(env!(\"X\"), \"/c\"));\n";
        assert!(production_embeds(&d, &file, composed)
            .iter()
            .any(Result::is_err));
    }

    /// The evaluator's fingerprint must follow `include_str!` OUT of recipes/:
    /// the recipe files embed target-crate sources (td-init, td-util, …) that
    /// live elsewhere in the tree, and a root set that stopped at recipes/ would
    /// reuse an evaluator emitting yesterday's source as this build's recipe.
    #[test]
    fn embedded_sources_outside_the_crate_join_the_fingerprint() {
        let d = scratch("embed");
        let crate_src = d.join("recipes/src/recipes");
        let outside = d.join("td-util/src");
        std::fs::create_dir_all(&crate_src).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("free.rs"), "// embedded\n").unwrap();
        std::fs::write(crate_src.join("local.h"), "// local\n").unwrap();
        let recipe = crate_src.join("td-util.rs");
        std::fs::write(
            &recipe,
            "const A: &str = include_str!(\"../../../td-util/src/free.rs\");\n\
             const B: &str = include_str!(\"local.h\");\n\
             const C: &str = include_str!(\"../../../td-util/src/gone.rs\");\n",
        )
        .unwrap();

        let found = embedded_include_paths(&[recipe.clone()]).unwrap();
        let has = |needle: &str| found.iter().any(|p| p.ends_with(needle));
        assert!(
            has("td-util/src/free.rs"),
            "must follow the crate: {found:?}"
        );
        assert!(has("local.h"), "and keep in-tree includes: {found:?}");
        // A literal naming nothing on disk invents no root (a commented-out or
        // stale include must not make the fingerprint unresolvable).
        assert!(!has("gone.rs"), "absent target must be dropped: {found:?}");

        // A COMPOSED path is a compile input the scan cannot resolve. Dropping it
        // silently is the stale-evaluator hazard itself, so it must fail closed.
        std::fs::write(
            &recipe,
            "const D: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
        )
        .unwrap();
        let err = embedded_include_paths(&[recipe]).unwrap_err();
        assert!(err.contains("composed path"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The real invariant, against the real tree: every literal include under the
    /// scanned crates resolves. A synthetic fixture cannot catch a form the tree
    /// grows later — this reds the first time one appears.
    #[test]
    fn every_literal_include_in_the_tree_resolves() {
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        // builder/ is the cargo cwd under `cargo test`; the repo root is its parent.
        let root = cwd.parent().unwrap_or(&cwd).to_path_buf();
        if !root.join("recipes/src").is_dir() {
            return; // not a repo checkout (packaged build) — nothing to assert
        }
        let roots = recipe_eval_fp_roots(&root).expect("composed include, or unreadable tree");
        for crate_dir in ["td-init", "td-login", "td-util", "td-sh"] {
            assert!(
                roots.iter().any(|r| r.contains(crate_dir)),
                "{crate_dir} is embedded by a recipe but absent from the fingerprint roots"
            );
        }
    }

    /// The evaluator memo is the reason a warm tree needs no toolchain, so it
    /// must reuse ONLY an intact placement of the CURRENT recipes source — and
    /// name the reason when it will not, for the same reason stage0 does.
    #[test]
    fn recipe_eval_memo_reuses_only_a_matching_intact_build() {
        let d = scratch("re-memo");
        let base = d.join("re");
        let meta = base.join(".recipe-eval-meta");
        let bin = base.join("target/x86_64-unknown-linux-musl/release/td-recipe-eval");
        exec_file(&bin);
        let bin_s = bin.to_string_lossy().into_owned();
        let digest = crate::sha256::sha256_file(&bin).unwrap();
        std::fs::write(&meta, format!("fp1\n{bin_s}\n{digest}\n")).unwrap();
        assert_eq!(recipe_eval_memo_hit(&meta, "fp1"), Ok(bin_s.clone()));
        // The memo names a REWRITABLE path, so the contents are what it vouches
        // for: bytes that changed under a matching fingerprint are not the ones
        // memoized (a build that landed here and then failed assert-static).
        write_exec(&bin, "different bytes");
        let swapped = recipe_eval_memo_hit(&meta, "fp1").unwrap_err();
        assert!(swapped.contains("not the one memoized"), "{swapped}");
        std::fs::write(
            &meta,
            format!(
                "fp1\n{bin_s}\n{}\n",
                crate::sha256::sha256_file(&bin).unwrap()
            ),
        )
        .unwrap();
        // An edited recipes tree must rebuild rather than evaluate with the old
        // binary — a stale evaluator would emit yesterday's recipes.
        let moved = recipe_eval_memo_hit(&meta, "fp2").unwrap_err();
        assert!(moved.contains("fingerprint moved"), "{moved}");
        // A memo naming a binary that is gone must not be trusted.
        std::fs::remove_file(&bin).unwrap();
        let gone = recipe_eval_memo_hit(&meta, "fp1").unwrap_err();
        assert!(gone.contains("is missing"), "{gone}");
        // No memo at all is a miss, not a panic.
        let absent = recipe_eval_memo_hit(&base.join("nope"), "fp1").unwrap_err();
        assert!(absent.contains("no memo"), "{absent}");
        let _ = std::fs::remove_dir_all(&d);
    }

    // re #469 round-10 P0 #2: the lineage registry round-trip — absent reads
    // false (the verifier fails closed on it), a record persists idempotently,
    // and a malformed hash can neither write nor read (no path traversal out
    // of the registry dir).
    #[test]
    fn builder_lineage_registry_roundtrip_and_fail_closed() {
        let d = scratch("lineage");
        let dir = d.join("registry");
        let h = format!("sha256:{}", "cd".repeat(32));
        assert!(!builder_lineage_recorded_in(&dir, &h).unwrap());
        record_builder_lineage_in(&dir, &h, "/gnu/store/x-td-builder-0.1.0", "fp").unwrap();
        assert!(builder_lineage_recorded_in(&dir, &h).unwrap());
        // Idempotent: a re-record of the same bytes is a no-op, never an error.
        record_builder_lineage_in(&dir, &h, "/gnu/store/x-td-builder-0.1.0", "fp").unwrap();
        // Malformed hashes are rejected before any filesystem access.
        assert!(record_builder_lineage_in(&dir, "sha256:../escape", "c", "f").is_err());
        assert!(builder_lineage_recorded_in(&dir, "md5:00").is_err());
        assert!(builder_lineage_recorded_in(&dir, "sha256:").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
