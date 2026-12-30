#![deny(unsafe_code)]
//! td-util — the static, dependency-free multicall behind td's diagnostics and
//! PRE-PIVOT userland: the applets that must run where uutils' coreutils cannot,
//! and that need no syscall surface beyond what safe `std` already exposes.
//!
//! Two kinds of caller, one reason. `clear`/`which`/`free`/`ps`/`dmesg`/`hwcheck`/`less`/`reset`
//! are names uutils does not provide at all — `less` not quite: uutils has a pager
//! behind a feature flag that compiles a crossterm stack in, which is a dependency
//! this image does not take, so busybox was being carried for `more` alone.
//! `sha256sum` and `sha512sum` use td-primitives for their digests.
//! `cat`/`chmod`/`chown`/`ln`/`mkdir`/`printf`/`readlink`/`rm`/`sleep`/`test` it
//! DOES provide — dynamically linked, against a runtime closure that the pre-pivot
//! initramfs has no loader for and that the boot self-check exists to report the
//! breakage of; `mv` too, for a jailed foreign runtime where /td/store is not
//! mounted. Both sets need a binary that works when the closure does not, which
//! is what this one is.
//!
//! uutils owns those `/bin` names (the farms are disjoint), so these are reached
//! as `td-util <applet>` — the same explicit form the `busybox <applet>` calls
//! they replace used.
//!
//! Dispatch is on argv[0]'s basename, the busybox/uutils convention, so a
//! `/bin/<applet> -> td-util` symlink runs that applet. An explicit
//! `td-util <applet> [args]` form covers the un-symlinked case.
//!
//! A third kind replaces busybox in the build graph: `find`, `xargs`, `cmp`,
//! `diff`, `od`, `uname`, `gzip`/`gunzip`/`zcat`, `cpio` and `gen_init_cpio`, the tools recipes
//! and the initramfs build drive. Each takes the subset those callers use and
//! refuses the rest rather than guessing at it. `gzip` decodes with the engine's
//! inflater and CRC, included below, so one decoder serves source preparation
//! and this. `tar` extracts plain or gzip archives with the engine's shared
//! parser and creates them with its ustar writer; its `--help` states the
//! supported flags and resource limits.
//!
//! Terminal and file operations outside safe std live in sys.rs. The confinement tests pin the instructions, operations and callers
//! recorded in UNSAFE.md, td-util.

mod accounts;
mod cat;
mod cmp;
mod cpio;
mod date;
#[path = "../../td-init/src/devt.rs"]
mod devt;
mod environment;
mod filelist;
mod filters;
mod identity;
mod links;
mod moves;
mod numbers;
mod pathnames;
#[path = "../../td-regex/src/regex.rs"]
#[allow(dead_code)]
mod regex;
mod sections;
mod system;
mod text;
// The engine's CRC, td-inflate's inflater and encoder and the rest of ENGINE
// below, the ones source preparation trusts, rather than a second copy. The
// confinement tests below pin each attribute and scan each file.
#[path = "../../td-alloc/src/lib.rs"]
#[allow(dead_code)]
mod allocation;
#[path = "../../engine/src/crc32.rs"]
#[allow(dead_code)]
// The engine file's own tests, held to the engine's lints rather than these.
#[cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]
mod crc32;
#[path = "../../td-alloc-std/src/hash_map.rs"]
mod hash_map;
// td-inflate's DEFLATE encoder, for `gzip`.
#[path = "../../td-inflate/src/deflate.rs"]
#[allow(dead_code, reason = "gzip writes a member a part at a time")]
mod deflate;
mod diff;
mod dmesg;
mod fileattr;
mod fileops;
mod find;
mod flock;
mod free;
mod gen_init_cpio;
use model_glob as glob;
mod gz;
#[path = "../../td-inflate/src/gzip.rs"]
#[allow(dead_code)]
// The engine file's own tests, held to the engine's lints rather than these.
#[cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]
mod gzip;
mod hwcheck;
mod less;
#[path = "../../td-util-model/src/model_archive.rs"]
mod model_archive;
#[path = "../../td-util-model/src/model_bytes.rs"]
mod model_bytes;
#[path = "../../td-util-model/src/model_diff.rs"]
mod model_diff;
#[path = "../../td-util-model/src/model_glob.rs"]
mod model_glob;
#[path = "../../td-util-model/src/model_memory.rs"]
mod model_memory;
#[path = "../../td-util-model/src/model_predicate.rs"]
mod model_predicate;
#[path = "../../td-util-model/src/model_printf.rs"]
mod model_printf;
#[path = "../../td-util-model/src/model_process.rs"]
mod model_process;
mod od;
mod printf;
mod procfs;
mod ps;
mod reset;
mod shasum;
mod sleep;
#[path = "../../td-svc-model/src/stat_fields.rs"]
mod stat_fields;
mod sys;
mod tar;
#[path = "../../engine/src/tar_extract.rs"]
#[allow(dead_code)]
mod tar_extract;
#[path = "../../engine/src/tar_write.rs"]
mod tar_write;
mod term;
mod test;
mod truth;
mod uname;
mod which;
mod xargs;

use std::io::Write;
use std::process::ExitCode;

#[derive(Clone, Copy)]
enum Applet {
    Text(fn(&[String]) -> Result<u8, String>),
    Bytes(fn(&allocation::Alloc, &[std::ffi::OsString]) -> Result<u8, String>),
    Native(fn(std::env::ArgsOs) -> u8),
}

/// Every applet this multicall serves, paired with the function that runs it.
/// ONE table, so a name cannot exist without an arm or an arm without a name —
/// `--list`, argv[0] dispatch, and the shipped /bin symlink farm all read it.
const APPLETS: &[(&str, Applet)] = &[
    ("basename", Applet::Bytes(pathnames::basename)),
    ("cat", Applet::Bytes(cat::run)),
    ("chmod", Applet::Bytes(fileattr::chmod)),
    ("chown", Applet::Bytes(fileattr::chown)),
    ("clear", Applet::Text(clear)),
    ("cmp", Applet::Text(cmp::run)),
    ("cp", Applet::Bytes(fileops::cp)),
    ("cpio", Applet::Text(cpio::run)),
    ("cut", Applet::Bytes(filters::cut)),
    ("date", Applet::Bytes(date::run)),
    ("dd", Applet::Bytes(numbers::dd)),
    ("df", Applet::Bytes(system::df)),
    ("diff", Applet::Text(diff::run)),
    ("dirname", Applet::Bytes(pathnames::dirname)),
    ("dmesg", Applet::Text(dmesg::run)),
    ("du", Applet::Bytes(filelist::du)),
    ("echo", Applet::Bytes(text::echo)),
    ("env", Applet::Bytes(environment::env)),
    ("expr", Applet::Bytes(numbers::expr)),
    ("false", Applet::Bytes(truth::failure)),
    ("find", Applet::Bytes(find::run)),
    ("flock", Applet::Native(flock::run)),
    ("fold", Applet::Bytes(filters::fold)),
    ("free", Applet::Text(free::run)),
    ("gen_init_cpio", Applet::Text(gen_init_cpio::run)),
    ("gunzip", Applet::Text(gz::gunzip)),
    ("gzip", Applet::Text(gz::gzip)),
    ("head", Applet::Bytes(sections::head)),
    ("hwcheck", Applet::Text(hwcheck::run)),
    ("id", Applet::Bytes(identity::id)),
    ("install", Applet::Bytes(fileops::install)),
    ("kill", Applet::Bytes(system::kill)),
    ("less", Applet::Text(less::run)),
    ("link", Applet::Bytes(links::link)),
    ("ln", Applet::Bytes(fileops::ln)),
    ("ls", Applet::Bytes(filelist::ls)),
    ("mkdir", Applet::Bytes(fileops::mkdir)),
    ("mkfifo", Applet::Bytes(system::mkfifo)),
    ("mknod", Applet::Bytes(system::mknod)),
    ("mktemp", Applet::Bytes(fileops::mktemp)),
    ("mv", Applet::Bytes(fileops::mv)),
    ("od", Applet::Text(od::run)),
    ("printenv", Applet::Bytes(environment::printenv)),
    ("printf", Applet::Bytes(printf::run)),
    ("ps", Applet::Text(ps::run)),
    ("pwd", Applet::Bytes(pathnames::pwd)),
    ("readlink", Applet::Bytes(fileops::readlink)),
    ("reset", Applet::Native(reset::run)),
    ("rm", Applet::Bytes(fileops::rm)),
    ("rmdir", Applet::Bytes(fileops::rmdir)),
    ("seq", Applet::Bytes(numbers::seq)),
    (
        "sha256sum",
        Applet::Text(shasum::run::<td_primitives::sha::Sha256>),
    ),
    (
        "sha512sum",
        Applet::Text(shasum::run::<td_primitives::sha::Sha512>),
    ),
    ("sleep", Applet::Text(sleep::run)),
    ("sort", Applet::Bytes(filters::sort)),
    ("stat", Applet::Bytes(filelist::stat)),
    ("sync", Applet::Bytes(system::sync)),
    ("tail", Applet::Bytes(sections::tail)),
    ("tar", Applet::Native(tar::run)),
    ("tee", Applet::Bytes(text::tee)),
    ("test", Applet::Text(test::run)),
    ("timeout", Applet::Bytes(system::timeout)),
    ("touch", Applet::Bytes(fileops::touch)),
    ("tr", Applet::Bytes(filters::tr)),
    ("true", Applet::Bytes(truth::run)),
    ("tty", Applet::Bytes(system::tty)),
    ("uname", Applet::Text(uname::run)),
    ("uniq", Applet::Bytes(filters::uniq)),
    ("unlink", Applet::Bytes(links::unlink)),
    ("wc", Applet::Bytes(sections::wc)),
    ("which", Applet::Text(which::run)),
    ("whoami", Applet::Bytes(identity::whoami)),
    ("xargs", Applet::Text(xargs::run)),
    ("yes", Applet::Bytes(text::yes)),
    ("zcat", Applet::Text(gz::zcat)),
];

/// A plain loop rather than an iterator search: this file is embedded verbatim
/// into the recipe, and the ladder guard scans step content for host-tool names
/// that the search combinator happens to share.
fn lookup(name: &str) -> Option<Applet> {
    for (n, run) in APPLETS {
        if *n == name {
            return Some(*run);
        }
    }
    None
}

fn names() -> Vec<&'static str> {
    APPLETS.iter().map(|(n, _)| *n).collect()
}

fn basename(path: &str) -> &str {
    match path.rsplit('/').next() {
        Some(b) => b,
        None => path,
    }
}

/// Write to stdout, treating a closed reader as a clean exit. `print!`/`println!`
/// PANIC when the write fails, and Rust leaves SIGPIPE ignored, so `ps | head`
/// would abort the process — which the no-panic rule forbids.
pub fn emit(text: &str) -> Result<(), String> {
    emit_bytes(text.as_bytes())
}

/// `emit` for bytes that need not be UTF-8: file contents, paths.
pub fn emit_bytes(bytes: &[u8]) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Diagnostics to stderr. `eprintln!` panics on a failed write for the same
/// reason `println!` does (and `panic = "abort"` turns that into a SIGABRT on
/// `2>/dev/full`), and there is nowhere left to report a failure to report a
/// failure — so drop it and let the exit code carry the outcome.
pub fn emit_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes()).and_then(|()| err.flush());
}

/// `clear` writes the vt100 sequence: cursor home, erase display, erase
/// scrollback. A terminfo lookup would need a terminfo database on the image;
/// both consoles td ships (the kernel VT and the ttyS0 serial console) honour
/// these three, which is also what busybox `clear` emits.
fn clear(_args: &[String]) -> Result<u8, String> {
    emit("\x1b[H\x1b[2J\x1b[3J")?;
    Ok(0)
}

fn usage() -> String {
    format!(
        "td-util: static multicall; applets: {}\n\
         usage: td-util <applet> [args]  (or invoke through a /bin/<applet> symlink)",
        names().join(" ")
    )
}

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let prog = args.next().unwrap_or_default();
    let spelled = prog.to_string_lossy();
    let invoked = basename(&spelled);
    let explicit;
    // A login shell is invoked as -false. Its operands must never select an applet.
    let name = if invoked == "-false" {
        "false"
    } else if lookup(invoked).is_some() {
        invoked
    } else {
        explicit = args.next();
        explicit
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("")
    };
    if name == "--list" {
        let listing = format!("{}\n", names().join("\n"));
        return match emit(&listing) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                emit_err(&format!("td-util: {e}\n"));
                ExitCode::from(1)
            }
        };
    }
    let Some(applet) = lookup(name) else {
        emit_err(&format!("{}\n", usage()));
        return ExitCode::from(2);
    };
    let result = match applet {
        Applet::Bytes(run) => {
            let admission = allocation::Alloc::UNLIMITED;
            let mut argv = Vec::new();
            for arg in args {
                if allocation::push_in(&admission, &mut argv, arg).is_err() {
                    emit_err("td-util: out of memory\n");
                    return ExitCode::from(1);
                }
            }
            run(&admission, &argv)
        }
        Applet::Native(run) => return ExitCode::from(run(args)),
        Applet::Text(run) => {
            let argv: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
            run(&argv)
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(msg) => {
            emit_err(&format!("{name}: {msg}\n"));
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn mkdir_reserves_all_paths_before_creating_directories() {
        let dir = td_fs::TempDir::new("mkdir-allocation").unwrap();
        let mut args = vec![std::ffi::OsString::from("-p")];
        for name in ["a", "b", "c", "d", "e"] {
            args.push(dir.join(name).into_os_string());
        }
        let mut attempts = 0;
        loop {
            match fileops::mkdir(&allocation::Alloc::new(attempts), &args) {
                Ok(1) => {
                    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
                    attempts += 1;
                    assert!(attempts <= 5);
                }
                result => {
                    assert_eq!(result, Ok(0));
                    assert!(attempts > 0);
                    break;
                }
            }
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5);
        let unlimited = allocation::Alloc::UNLIMITED;
        assert_eq!(fileops::mkdir(&unlimited, &args), Ok(0));
    }

    #[test]
    fn basename_strips_every_leading_component() {
        assert_eq!(basename("/bin/ps"), "ps");
        assert_eq!(basename("ps"), "ps");
        assert_eq!(basename("/td/store/abc-td-util/bin/free"), "free");
        // A trailing slash yields an empty basename rather than the parent -- it
        // is not an applet, so dispatch falls through to the argv[1] form.
        assert_eq!(basename("/bin/"), "");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn touch_reserves_all_paths_before_creating_files() {
        let dir = td_fs::TempDir::new("touch-allocation").unwrap();
        let args: Vec<_> = ["a", "b", "c", "d", "e"]
            .map(|s| dir.join(s).into_os_string())
            .into();
        let mut attempts = 0;
        loop {
            match fileops::touch(&allocation::Alloc::new(attempts), &args) {
                Ok(1) => {
                    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
                    attempts += 1;
                    assert!(attempts <= args.len());
                }
                result => {
                    assert_eq!(result, Ok(0));
                    assert!(attempts > 0);
                    break;
                }
            }
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), args.len());
        let unlimited = allocation::Alloc::UNLIMITED;
        assert_eq!(fileops::touch(&unlimited, &args), Ok(0));
    }

    #[test]
    fn applet_list_is_sorted_and_unique() {
        let mut sorted = names();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, names(), "APPLETS must be sorted and duplicate-free");
    }

    /// Every listed name resolves to a callable arm. The table makes that true by
    /// construction (deleting an arm deletes its name), which is the point: the
    /// previous shape re-stated the list in a `matches!` and stayed green when an
    /// arm was deleted.
    #[test]
    fn every_listed_applet_resolves_to_an_arm() {
        for n in names() {
            assert!(lookup(n).is_some(), "applet '{n}' is listed but has no arm");
        }
        assert!(lookup("nosuch").is_none());
        assert!(lookup("").is_none());
    }
}

/// The crate's `unsafe` surface, asserted against its own source TEXT.
///
/// td-util is a target-side unsafe exception (UNSAFE.md, td-util), and like
/// every other the exception is worth what its confinement is worth.
/// The compiler checks that `unsafe` appears only where a scoped `#[allow]`
/// permits it; it cannot check that there is exactly TWO such allows, that the
/// assembly body is the audited one, that the syscall number and the three ioctl
/// requests are the amended ones, or that nothing but `term.rs` can reach them.
/// These do, by reading `src/` off disk.
#[cfg(test)]
mod confinement {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use std::path::Path;
    use td_source_scan::{self as scan, squeeze, unsafe_allows, unsafe_blocks, unsafe_items};

    /// Every source file of the crate, read from disk: see `scan::read_tree`.
    fn walk() -> scan::Tree {
        let base = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
        scan::read_tree(base).unwrap()
    }

    fn sources() -> Vec<(String, String)> {
        walk().rs
    }

    fn source(name: &str) -> String {
        scan::source(&sources(), name)
    }

    fn squeezed() -> String {
        scan::squeezed(&sources())
    }

    /// How a syscall number is declared, assembled rather than written out: the
    /// scan above refuses this spelling in every file but `sys.rs`, and this
    /// file is one of the sources it reads.
    const DECL: &str = concat!("const", "SYS_");

    /// The syscall roster and x86-64 numbers.
    ///
    /// The NUMBER is pinned, not just the name: renumbering `SYS_IOCTL` to a
    /// neighbour would otherwise change which kernel call this crate makes
    /// while every name-based assertion still passed. 16 is `ioctl`; 15 is
    /// `rt_sigreturn` and 17 is `pread64`, which is what a fat-finger would reach.
    const AMENDED: &[(&str, &str)] = &[
        ("SYS_FCNTL", "72"),
        ("SYS_FLOCK", "73"),
        ("SYS_FSTATFS", "138"),
        ("SYS_GETPGRP", "111"),
        ("SYS_IOCTL", "16"),
        ("SYS_KILL", "62"),
        ("SYS_MKNOD", "133"),
        ("SYS_RT_SIGPROCMASK", "14"),
        ("SYS_RT_SIGTIMEDWAIT", "128"),
        ("SYS_SETPGID", "109"),
        ("SYS_SYNC", "162"),
        ("SYS_SYNCFS", "306"),
        ("SYS_UMASK", "95"),
    ];

    const CALL: &str = concat!("sys", "call3");

    /// Each ioctl request is a separate operation, value-pinned.
    const REQUESTS: &[(&str, &str)] = &[
        ("TCGETS", "0x5401"),
        ("TCSETS", "0x5402"),
        ("TIOCGWINSZ", "0x5413"),
        ("FICLONE", "0x4004_9409"),
    ];

    // The private node helper saves and restores the creation mask.
    const MASK_SITES: usize = 2;

    /// The typed wrappers reachable from the applets.
    const WRAPPERS: &[&str] = &[
        "termios_get",
        "termios_set",
        "window_size",
        "inherit_lock",
        "lock_descriptor",
        "reflink",
        "filesystem",
        "sync_all",
        "sync_mount",
        "make_fifo",
        "make_device",
        "send_signal",
        "own_group",
        "current_group",
        "block_timeout",
        "unblock_cancellation",
        "restore_on_exec",
        "wait_timeout",
    ];

    /// Neighbours of the three that are deliberately NOT in the surface, each
    /// one request-number digit away from something admitted. Checked against
    /// `sys.rs` alone: it is the only file whose text can reach the kernel, since
    /// the call sites below are pinned whole and all live there.
    const REFUSED: &[&str] = &["TCSETSW", "TCSETSF", "TIOCSWINSZ", "TIOCSTI", "TIOCSCTTY"];

    /// The sibling files this crate compiles by `#[path]`, and the squeezed
    /// attribute that reaches each. Nothing else may leave `src/`.
    const ENGINE: &[(&str, &str)] = &[
        (
            "devt.rs",
            concat!("#[", "path=\"../../td-init/src/devt.rs\"]"),
        ),
        (
            "regex.rs",
            concat!("#[", "path=\"../../td-regex/src/regex.rs\"]"),
        ),
        (
            "model_archive.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_archive.rs\"]"),
        ),
        (
            "model_printf.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_printf.rs\"]"),
        ),
        (
            "model_bytes.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_bytes.rs\"]"),
        ),
        (
            "model_predicate.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_predicate.rs\"]"),
        ),
        (
            "model_glob.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_glob.rs\"]"),
        ),
        (
            "model_diff.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_diff.rs\"]"),
        ),
        (
            "stat_fields.rs",
            concat!("#[", "path=\"../../td-svc-model/src/stat_fields.rs\"]"),
        ),
        (
            "model_process.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_process.rs\"]"),
        ),
        (
            "model_memory.rs",
            concat!("#[", "path=\"../../td-util-model/src/model_memory.rs\"]"),
        ),
        (
            "allocation.rs",
            concat!("#[", "path=\"../../td-alloc/src/lib.rs\"]"),
        ),
        (
            "hash_map.rs",
            concat!("#[", "path=\"../../td-alloc-std/src/hash_map.rs\"]"),
        ),
        (
            "tar_extract.rs",
            concat!("#[", "path=\"../../engine/src/tar_extract.rs\"]"),
        ),
        (
            "crc32.rs",
            concat!("#[", "path=\"../../engine/src/crc32.rs\"]"),
        ),
        (
            "deflate.rs",
            concat!("#[", "path=\"../../td-inflate/src/deflate.rs\"]"),
        ),
        (
            "gzip.rs",
            concat!("#[", "path=\"../../td-inflate/src/gzip.rs\"]"),
        ),
        (
            "tar_write.rs",
            concat!("#[", "path=\"../../engine/src/tar_write.rs\"]"),
        ),
    ];

    #[test]
    fn shared_filesystem_wrappers_have_only_the_expected_callers() {
        for (name, source) in sources() {
            let text = squeeze(&source);
            if name == "fileops.rs" {
                let text = text.replace(concat!("td_", "fs::TempDir"), "");
                let call = concat!("td_", "fs::touch_path(p,reference.as_ref(),access,modify)");
                assert_eq!(text.matches(call).count(), 1);
                assert_eq!(text.matches(concat!("td_", "fs::")).count(), 1);
            } else if name == "tar.rs" {
                for call in [
                    concat!("td_", "fs::has_attributes(file)"),
                    concat!("td_", "fs::has_attributes(staged)"),
                    concat!("td_", "fs::rename_entry(&directory,temp,&directory,name)"),
                ] {
                    assert_eq!(text.matches(call).count(), 1, "{call}");
                }
                assert_eq!(text.matches(concat!("td_", "fs::")).count(), 4);
            } else if name == "filelist.rs" {
                let text = text.replace(concat!("td_", "fs::TempDir"), "");
                assert_eq!(
                    text.matches(concat!("td_", "fs::device_numbers(m.rdev())"))
                        .count(),
                    2
                );
                assert_eq!(text.matches(concat!("td_", "fs::")).count(), 2);
            } else if name == "gz.rs" {
                for call in [
                    concat!("td_", "fs::replace_stream(&directory,name,0o600,"),
                    concat!("td_", "fs::rename_entry(&directory,staged,&directory,name)"),
                ] {
                    assert_eq!(text.matches(call).count(), 1, "{call}");
                }
                // Its tests' directory apart.
                let text = text.replace(concat!("td_", "fs::TempDir"), "");
                assert_eq!(text.matches(concat!("td_", "fs::")).count(), 2);
            } else {
                assert!(
                    !text
                        .replace(concat!("td_", "fs::TempDir"), "")
                        .contains(concat!("td_", "fs::")),
                    "{name}"
                );
            }
        }
    }

    /// The sibling files are compiled under this crate's `deny`, so an `allow`
    /// or an `unsafe` token in one would escape the `src/` scans: refuse both.
    #[test]
    fn the_engine_includes_are_pinned_and_hold_no_unsafe() {
        let main = squeeze(&source("main.rs"));
        for (file, attr) in ENGINE {
            assert_eq!(main.matches(attr).count(), 1, "{file}'s #[path] attribute");
            let (tree, source_file) = match *file {
                "regex.rs" => ("td-regex", *file),
                "devt.rs" => ("td-init", *file),
                "stat_fields.rs" => ("td-svc-model", *file),
                "hash_map.rs" => ("td-alloc-std", *file),
                "allocation.rs" => ("td-alloc", "lib.rs"),
                "gzip.rs" | "deflate.rs" => ("td-inflate", *file),
                name if name.starts_with("model_") => ("td-util-model", *file),
                _ => ("engine", *file),
            };
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join(tree)
                .join("src")
                .join(source_file);
            let text = scan::strip_comments(&std::fs::read_to_string(&path).unwrap());
            let text = text.replace(concat!("#![forbid(un", "safe_code)]"), "");
            assert!(!text.contains(concat!("un", "safe")), "{file} names unsafe");
            for construct in scan::DECOUPLING {
                assert!(!squeeze(&text).contains(construct), "{file}: `{construct}`");
            }
        }
    }

    /// Reading the directory only equals reading `main.rs` if the two agree, so
    /// assert it: a `mod` whose file the scan missed — an `#[path]` attribute
    /// pointing outside `src/`, say — would make every assertion below vacuous
    /// for exactly the file that needed checking.
    #[test]
    fn the_scan_covers_every_module_the_crate_declares() {
        let files = sources();
        let declared: Vec<String> = scan::declared_modules(&files)
            .into_iter()
            .filter(|d| !ENGINE.iter().any(|(f, _)| f == d))
            .collect();
        for target in &declared {
            assert!(
                files.iter().any(|(f, _)| f == target),
                "module '{target}' is declared but was not scanned"
            );
        }
        assert_eq!(
            declared.len(),
            files.len().saturating_sub(1),
            "each file beside main.rs must have a module declaration"
        );
        // ...and nothing scanned is orphaned: a file present but declared by no
        // `mod` line is either dead or reached a way this scan does not model.
        for (path, _) in &files {
            assert!(
                path == "main.rs" || declared.iter().any(|d| d == path),
                "'{path}' was scanned but no `mod` line declares it"
            );
        }
    }

    /// `src/` holds these files and nothing else.
    ///
    /// The scan above proves every `mod` line has a file and every file has a
    /// `mod` line, which is a closed loop that says nothing about WHICH files:
    /// a `mod` line and its file added together satisfy both halves. This pins
    /// the set the UNSAFE.md amendment was written against.
    ///
    /// The second half is why the collector keeps non-`.rs` files rather than
    /// skipping them: `src/sys.inc` is invisible to a `.rs`-only scan and
    /// compiles perfectly well through the constructs refused below.
    #[test]
    fn src_holds_exactly_the_scanned_modules() {
        let scan::Tree { rs, other } = walk();
        let paths: Vec<&str> = rs.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "accounts.rs",
                "cat.rs",
                "cmp.rs",
                "cpio.rs",
                "date.rs",
                "diff.rs",
                "dmesg.rs",
                "environment.rs",
                "fileattr.rs",
                "filelist.rs",
                "fileops.rs",
                "filters.rs",
                "find.rs",
                "flock.rs",
                "free.rs",
                "gen_init_cpio.rs",
                "gz.rs",
                "hwcheck.rs",
                "identity.rs",
                "less.rs",
                "links.rs",
                "main.rs",
                "moves.rs",
                "numbers.rs",
                "od.rs",
                "pathnames.rs",
                "printf.rs",
                "procfs.rs",
                "ps.rs",
                "reset.rs",
                "sections.rs",
                "shasum.rs",
                "sleep.rs",
                "sys.rs",
                "system.rs",
                "tar.rs",
                "term.rs",
                "test.rs",
                "text.rs",
                "truth.rs",
                "uname.rs",
                "which.rs",
                "xargs.rs",
            ],
            "the crate's file set changed"
        );
        assert!(
            other.is_empty(),
            "src/ holds a non-.rs file no scan here reads: {other:?}"
        );
    }

    #[test]
    fn only_the_syscall_and_mask_restoration_are_unsafe() {
        // Every spelling counts against the same budget of two: the outer form,
        // the inner form a new module could carry at its top, and a multi-lint
        // group with the lint somewhere in the middle of it.
        assert_eq!(
            sources()
                .iter()
                .map(|(_, t)| unsafe_allows(t))
                .sum::<usize>(),
            2,
            "expected one scoped unsafe allow per pinned boundary"
        );
        assert_eq!(
            sources()
                .iter()
                .map(|(_, t)| unsafe_blocks(t))
                .sum::<usize>(),
            2,
            "expected one unsafe block per pinned boundary"
        );
        for form in ["fn", "impl", "trait"] {
            assert_eq!(
                sources()
                    .iter()
                    .map(|(_, t)| unsafe_items(t, form))
                    .sum::<usize>(),
                0,
                "no item of this form may exist in this crate: {form}"
            );
        }
        // These would make the scanned text stop describing the compiled crate,
        // and every assertion here reads text. The pinned engine includes are
        // the exceptions, each removed once.
        let mut squeezed = squeezed();
        for (_, attr) in ENGINE {
            squeezed = squeezed.replacen(attr, "", 1);
        }
        for construct in scan::DECOUPLING {
            assert_eq!(
                squeezed.matches(construct).count(),
                0,
                "`{construct}` would decouple the compiled crate from the scanned source"
            );
        }
    }

    /// The scoped allow is only sound under a crate-level `deny`.
    ///
    /// td-util was `forbid(unsafe_code)` until `less` needed to take a keystroke
    /// without waiting for Enter. `forbid` cannot be relaxed by an inner
    /// attribute, which is exactly why it had to become `deny` — and `deny` CAN
    /// be relaxed, so the count below is what stops a second module quietly
    /// allowing itself the same thing.
    #[test]
    fn the_unsafe_lint_is_named_exactly_three_times() {
        let squeezed = squeezed();
        let lint = concat!("unsafe_", "code");
        assert_eq!(
            squeezed.matches(lint).count(),
            3,
            "the crate deny and the two scoped allows"
        );
        assert_eq!(
            squeezed.matches(&format!("{}![deny({lint})]", "#")).count(),
            1,
            concat!("the crate root must DENY unsafe", "_code")
        );
        assert_eq!(
            squeezed
                .matches(&format!("{}![forbid({lint})]", "#"))
                .count(),
            0,
            "forbid cannot host the scoped allow sys.rs needs; this must be deny"
        );
    }

    /// Inline assembly is reachable only through the one pinned body.
    #[test]
    fn the_only_route_to_inline_assembly_is_the_pinned_one() {
        let squeezed = squeezed();
        for form in [
            concat!("as", "m!"),
            concat!("global_as", "m!"),
            concat!("naked_as", "m!"),
        ] {
            let expected = usize::from(form == concat!("as", "m!"));
            assert_eq!(
                squeezed.matches(form).count(),
                expected,
                "inline assembly outside the one pinned body: {form}"
            );
        }
    }

    /// Every syscall is declared in one place and value-pinned.
    ///
    /// Read off the WHITESPACE-SQUEEZED source, because a line is not a unit
    /// Rust cares about: two `const SYS_…` items sharing one line are two items
    /// to the compiler, and the second shadows the roster's at every call site
    /// below it. A line-oriented scan with a fixed-spacing prefix would see one
    /// and pass.
    #[test]
    fn the_syscall_surface_matches_the_roster() {
        let sys = squeeze(&source("sys.rs"));
        let mut declared: Vec<(String, String)> = Vec::new();
        for (offset, _) in sys.match_indices(DECL) {
            let rest = sys.get(offset + DECL.len()..).unwrap_or_default();
            if let Some((name, value)) = rest.split_once(':') {
                let number = value
                    .strip_prefix("usize=")
                    .unwrap_or(value)
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                declared.push((format!("{}{name}", "SYS_"), number));
            }
        }
        // Every declaration the scan SAW was also parsed. Without this the
        // roster is a claim about the declarations that happened to match a
        // spelling, and one written any other way is simply absent from it.
        assert_eq!(
            declared.len(),
            sys.matches(DECL).count(),
            "a syscall-number declaration was not parsed"
        );
        declared.sort();
        let expected: Vec<(String, String)> = AMENDED
            .iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect();
        assert_eq!(declared, expected, "the confined syscall roster changed");

        // And nowhere else may declare one, or the roster above is a claim
        // about a single file rather than about the crate.
        for (name, text) in sources() {
            if name == "sys.rs" {
                continue;
            }
            assert!(
                !squeeze(&text).contains(DECL),
                "{name} declares a syscall number; the roster lives in sys.rs"
            );
        }

        // Every mention of the prefix is accounted for: one declaration and one
        // use per wrapper, and NOTHING else. Without this the roster is a claim
        // about `const` items only — a `static SYS_IOCTL: usize = 200;` inside a
        // wrapper shadows the roster's at the point of use and leaves the
        // declaration scan, the call-site pin (which matches the NAME) and the
        // named-constant check all green.
        assert_eq!(
            sys.matches(concat!("SYS", "_")).count(),
            AMENDED.len() + WRAPPERS.len() + MASK_SITES,
            "sys.rs names a syscall constant somewhere that is neither its one \
             declaration nor one of its call sites; it may be shadowed there"
        );
    }

    /// The requests are declared once each, value-pinned, in sys.rs.
    ///
    /// `ioctl(2)`'s number says nothing about what it DOES; the request does.
    /// `TCSETS` mistyped as `TCSETSF` still compiles, still passes every scan
    /// that reads the syscall number, and discards whatever the reader had
    /// already typed at the terminal.
    #[test]
    fn the_ioctl_requests_are_value_pinned() {
        let sys = squeeze(&source("sys.rs"));
        for (name, value) in REQUESTS {
            assert_eq!(
                sys.matches(&format!("const{name}:usize={value};")).count(),
                1,
                "{name} must be declared exactly once in sys.rs as {value}"
            );
            // Declared once and used once: any further mention is a place the
            // pinned constant could be shadowed or recomputed.
            assert_eq!(
                sys.matches(name).count(),
                2,
                "{name} must be named exactly twice: its declaration and its call site"
            );
            for (file, text) in sources() {
                if file == "sys.rs" {
                    continue;
                }
                assert!(
                    !squeeze(&text).contains(&format!("const{name}")),
                    "{file} declares an ioctl request; they belong in sys.rs"
                );
            }
        }
        for refused in REFUSED {
            assert_eq!(
                sys.matches(refused).count(),
                0,
                "{refused} is deliberately outside this crate's ioctl surface"
            );
        }
    }

    /// The call sites select their syscall through the ONE named constant, and
    /// the entry point is named nowhere but at its definition and those calls.
    ///
    /// Without the first half the roster is only a claim about declarations: a
    /// bare `(999, ...)` would reach an unaudited kernel call while leaving the
    /// constant untouched. Without the second, `let f = syscall3;` binds the
    /// entry point to a name this scan does not know and every later call goes
    /// through it — the pins below still match their sites, and the crate has a
    /// syscall surface nobody counted.
    #[test]
    fn every_syscall_call_site_uses_a_named_constant() {
        let text = source("sys.rs");
        let text = text.as_str();
        let mut sites = 0usize;
        let mut mentions = 0usize;
        let mut selected: Vec<String> = Vec::new();
        for (offset, _) in text.match_indices(CALL) {
            mentions += 1;
            let after = match text.get(offset + CALL.len()..) {
                Some(a) => match a.trim_start().strip_prefix('(') {
                    Some(args) => args.trim_start(),
                    None => continue,
                },
                None => continue,
            };
            // The definition itself takes `(n: usize, ...)`.
            if after.starts_with("n: usize") {
                continue;
            }
            sites += 1;
            let selector: String = after
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            assert!(
                AMENDED.iter().any(|(name, _)| *name == selector),
                "unreviewed syscall selector {selector}"
            );
            // The constant must BE the argument, not the start of an expression:
            // `SYS_IOCTL + 1` selects a different call while spelling an audited
            // name.
            let rest = after.get(selector.len()..).unwrap_or("").trim_start();
            assert!(
                rest.starts_with(','),
                "the selector must be '{selector}' itself, not an expression built from it"
            );
            selected.push(selector);
        }
        assert_eq!(
            sites,
            WRAPPERS.len() + MASK_SITES,
            "one call per typed wrapper plus the creation mask pair"
        );
        selected.sort();
        assert_eq!(
            selected,
            [
                "SYS_FCNTL",
                "SYS_FLOCK",
                "SYS_FSTATFS",
                "SYS_GETPGRP",
                "SYS_IOCTL",
                "SYS_IOCTL",
                "SYS_IOCTL",
                "SYS_IOCTL",
                "SYS_KILL",
                "SYS_MKNOD",
                "SYS_MKNOD",
                "SYS_RT_SIGPROCMASK",
                "SYS_RT_SIGPROCMASK",
                "SYS_RT_SIGPROCMASK",
                "SYS_RT_SIGTIMEDWAIT",
                "SYS_SETPGID",
                "SYS_SYNC",
                "SYS_SYNCFS",
                "SYS_UMASK",
                "SYS_UMASK"
            ]
        );
        // ...and the definition, and NOTHING else. The loop skips any mention
        // not followed by `(`, which is the function ITEM: bind it once and
        // every later call goes through a name this scan does not know.
        assert_eq!(
            mentions,
            sites + 1,
            "mentioned somewhere that is not a call or its definition"
        );
    }

    /// The one permitted `unsafe` block is a REGION, and counting tokens inside
    /// it never bounds it: a second `asm!`, a second instruction in the SAME
    /// `asm!` ("syscall", "syscall"), or a raw pointer dereference all fit
    /// without changing any count — and `#[inline]` then multiplies whatever was
    /// added across every caller. So the block is pinned WHOLE, with whitespace
    /// squeezed out so the pin is immune to reformatting.
    ///
    /// This is what pins the REGISTERS. Everything else here pins what is handed
    /// to `syscall3`; only this pins where those arguments land, and `in("rsi")`
    /// changed to `in("rdx")` compiles, passes every other assertion, and hands
    /// the kernel a request number where the buffer pointer belongs.
    ///
    /// `options(nomem)` being ABSENT is part of the pin, not an omission: TCGETS
    /// and TIOCGWINSZ have the kernel WRITE through one of those pointers, and
    /// promising the compiler this asm touches no memory would let it keep a
    /// stale buffer across the call.
    #[test]
    fn the_confined_block_is_pinned_whole() {
        const BLOCK: &str = concat!(
            "un",
            "safe{core",
            "::arch::a",
            "sm!(\"syscall\",inlateout(\"rax\")nasisize=>ret,",
            "in(\"rdi\")a1,in(\"rsi\")a2,in(\"rdx\")a3,in(\"r10\")8usize,",
            "out(\"rcx\")_,out(\"r11\")_,options(nostack),);}"
        );
        let squeezed = squeezed();
        assert_eq!(
            squeezed.matches(BLOCK).count(),
            1,
            "the confined block's body changed; re-audit it and update this pin"
        );
        assert_eq!(
            squeezed.matches(concat!("a", "sm!")).count(),
            1,
            "exactly one inline-assembly invocation may exist in this crate"
        );
    }

    #[test]
    fn fifo_creation_has_a_fixed_kind_and_zero_device() {
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(sys.matches("constS_IFIFO:usize=0o010000;").count(), 1);
        assert_eq!(sys.matches("S_IFIFO").count(), 2);
        let args = "(SYS_MKNOD,path.as_ptr()asusize,S_IFIFO|(modeasusize&0o777),0,)";
        let fifo = format!("with_node_mode(mode,|mode|{{{CALL}{args}}})");
        assert_eq!(sys.matches(&fifo).count(), 1);
    }

    #[test]
    fn device_creation_accepts_only_character_and_block_kinds() {
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(
            sys.matches("enumDeviceKind{Character=0o020000,Block=0o060000,}")
                .count(),
            1
        );
        let args =
            "(SYS_MKNOD,path.as_ptr()asusize,kindasusize|(modeasusize&0o777),deviceasusize,)";
        let body = format!(
            "pubfnmake_device(path:&std::ffi::CStr,mode:Option<u32>,kind:DeviceKind,device:u32,)\
            ->io::Result<()>{{with_node_mode(mode,|mode|{{{CALL}{args}}})}}"
        );
        assert_eq!(sys.matches(&body).count(), 1);
    }

    #[test]
    fn only_node_creation_can_run_with_the_mask_cleared() {
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(sys.matches("with_node_mode").count(), 3);
        let body = format!(
            "fnwith_node_mode(mode:Option<u32>,call:implFnOnce(u32)->isize)->io::Result<()>{{\
             letSome(mode)=modeelse{{returncheck(call(0o666));}};\
             letold={CALL}(SYS_UMASK,0,0,0);check(old)?;letresult=call(mode);\
             check({CALL}(SYS_UMASK,oldasusize&0o777,0,0))?;check(result)}}"
        );
        assert_eq!(sys.matches(&body).count(), 1);
        assert_eq!(sys.matches("}fnwith_node_mode(").count(), 1);
    }

    /// The call sites, pinned WHOLE — every register, not just the selector.
    ///
    /// The roster pins WHICH syscall and the requests pin their values; this
    /// pins what is handed to each call. A descriptor and a request swapped past
    /// each other would still be `ioctl(2)`, still use named constants, and
    /// would ask file descriptor 0x5401 for something.
    #[test]
    fn every_call_site_is_pinned_whole() {
        const ARGUMENTS: &[&str] = &[
            "(SYS_FCNTL,file.as_raw_fd()asusize,F_SETFD,0)",
            "(SYS_FLOCK,fdasusize,flags,0)",
            "(SYS_FSTATFS,file.as_raw_fd()asusize,words.as_mut_ptr()asusize,0,)",
            "(SYS_IOCTL,dst.as_raw_fd()asusize,FICLONE,src.as_raw_fd()asusize,)",
            "(SYS_KILL,pidasusize,signalasusize,0)",
            "(SYS_MKNOD,path.as_ptr()asusize,S_IFIFO|(modeasusize&0o777),0,)",
            "(SYS_MKNOD,path.as_ptr()asusize,kindasusize|(modeasusize&0o777),deviceasusize,)",
            "(SYS_UMASK,0,0,0)",
            "(SYS_UMASK,oldasusize&0o777,0,0)",
            "(SYS_GETPGRP,0,0,0)",
            "(SYS_SETPGID,0,0,0)",
            "(SYS_RT_SIGPROCMASK,0,&maskas*constu64asusize,&mutoldas*mutu64asusize,)",
            "(SYS_RT_SIGPROCMASK,1,&unblockas*constu64asusize,0,)",
            "(SYS_RT_SIGPROCMASK,2,&previous.0as*constu64asusize,0,)",
            "(SYS_RT_SIGTIMEDWAIT,&WATCHas*constu64asusize,info.as_mut_ptr()asusize,deadline,)",
            "(SYS_SYNC,0,0,0)",
            "(SYS_SYNCFS,file.as_raw_fd()asusize,0,0)",
            "(SYS_IOCTL,fdasusize,TCGETS,out.as_mut_ptr()asusize,)",
            "(SYS_IOCTL,fdasusize,TCSETS,termios.as_ptr()asusize,)",
            "(SYS_IOCTL,fdasusize,TIOCGWINSZ,out.as_mut_ptr()asusize,)",
        ];
        assert_eq!(ARGUMENTS.len(), WRAPPERS.len() + MASK_SITES);
        let sys = squeeze(&source("sys.rs"));
        for pin in [
            "constF_SETFD:usize=2;",
            "constWATCH:u64=0x14007;",
            "letmutold=0u64;",
            "letbit=matchsignal{1|2|15=>1u64<<(signal-1),_=>returnErr(io::ErrorKind::InvalidInput.into()),};letunblock=bit&!previous.0;",
            "letmutinfo=[0u64;16];",
            "letts=[t.as_secs().min(i64::MAXasu64)asi64,i64::from(t.subsec_nanos()),];",
            "letdeadline=ifdelay.is_some(){ts.as_ptr()asusize}else{0};",
            "letmutmask=WATCH;ifmatches!(extra,1..=31|34..=64){mask|=1u64<<(extra-1);}",
            concat!("#[allow(un","safe_code)]pubfnrestore_on_exec(cmd:&mutstd::process::Command,previous:ChildMask){",
                    "usestd::os::unix::process::CommandExt;un","safe{cmd.pre_exec(move||{check(sys","call3(",
                    "SYS_RT_SIGPROCMASK,2,&previous.0as*constu64asusize,0,))});}}"),

            "letmutwords=[0u64;15];",
            "enumLockMode{Shared=1,Exclusive=2,Unlock=8,}",
            "letflags=modeasusize|ifnonblocking{4}else{0};",
        ] {
            assert_eq!(sys.matches(pin).count(), 1, "{pin}");
        }
        for arguments in ARGUMENTS {
            assert_eq!(
                sys.matches(&format!("{CALL}{arguments}")).count(),
                1,
                "the {CALL} call site is not the pinned one: {arguments}"
            );
        }
        // One call per pin in sys.rs, plus the definition.
        assert_eq!(
            squeezed().matches(&format!("{CALL}(")).count(),
            ARGUMENTS.len() + 1,
            "the raw entry point must be defined once and called once per pin"
        );
    }

    /// The raw entry point is private to its module.
    #[test]
    fn the_raw_entry_point_is_private_to_its_module() {
        let sys = squeeze(&source("sys.rs"));
        // The scoped allow is part of the pin: matching a bare `fn syscall3(`
        // would let a SECOND, unannotated definition satisfy "declared exactly
        // once" as long as the annotated one moved elsewhere in the file.
        assert_eq!(
            sys.matches(&format!(
                "{}{CALL}(",
                concat!("#[allow(un", "safe_code)]fn")
            ))
            .count(),
            1,
            "the raw entry point must be declared exactly once, under the scoped allow"
        );
        assert_eq!(
            sys.matches(&format!("fn{CALL}(")).count(),
            1,
            "the raw entry point must be declared exactly once"
        );
        assert_eq!(
            sys.matches(&format!("pubfn{CALL}(")).count(),
            0,
            "the raw entry point must not be public; module privacy is its confinement"
        );
        for (name, text) in sources() {
            if name == "sys.rs" {
                continue;
            }
            assert!(
                !squeeze(&text).contains(CALL),
                "{name} names the raw syscall entry point; only sys.rs may"
            );
        }
    }

    /// Only the named applets reach the typed wrappers.
    ///
    /// The wrappers are `pub`, so module privacy cannot hold them — this does.
    /// `term.rs` is where the termios layout lives and where raw mode is read
    /// back before it is trusted; a second caller would be a second place that
    /// decides what a termios byte means, which is the one thing that file
    /// exists to prevent.
    #[test]
    fn only_the_named_applets_reach_their_wrappers() {
        let prefix = concat!("sys", "::");
        // NOTHING may import an item OUT of the syscall module, or alias it.
        // Tokens off the un-squeezed text, because the forms differ only by
        // whitespace once it is gone: `use crate::{sys as t};` squeezes into one
        // word, and a prefix scan never sees the brace-group or the alias at
        // all. Either would give an audited call a name the scans below do not
        // look for, so the module may be named ONE way and no other.
        for (name, text) in sources() {
            for (offset, _) in text.match_indices("use") {
                let rest = text.get(offset..).unwrap_or_default();
                // The keyword, not a word ending in it (`reuse`), and followed
                // by ANY whitespace — a newline or a tab after `use` is the
                // same item to rustc and would slip a fixed `"use "` scan.
                let before_is_word = text
                    .get(..offset)
                    .and_then(|b| b.chars().next_back())
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                let after_is_space = rest
                    .get(3..)
                    .and_then(|a| a.chars().next())
                    .is_some_and(char::is_whitespace);
                if before_is_word || !after_is_space {
                    continue;
                }
                let item = match rest.match_indices(';').next() {
                    Some((end, _)) => rest.get(..end).unwrap_or(rest),
                    None => rest,
                };
                if !item
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|token| token == "sys")
                {
                    continue;
                }
                assert_eq!(
                    squeeze(item),
                    "usecrate::sys",
                    "{name} names the syscall module some way other than plain \
                     `use crate::sys;`; every call to it must stay spelled `{prefix}…` \
                     so the scans below can see it"
                );
            }
        }
        for wrapper in WRAPPERS {
            let callers: &[&str] = match *wrapper {
                "inherit_lock" | "lock_descriptor" => &["flock.rs"],
                "termios_get" | "termios_set" | "window_size" => &["term.rs"],
                "reflink" => &["fileops.rs"],
                "filesystem" => &["system.rs", "filelist.rs"],
                "sync_all" | "sync_mount" | "make_fifo" | "make_device" | "send_signal" => {
                    &["system.rs"]
                }
                "unblock_cancellation"
                | "current_group"
                | "own_group"
                | "block_timeout"
                | "restore_on_exec"
                | "wait_timeout" => &["system.rs"],
                _ => &[],
            };
            assert!(!callers.is_empty(), "unregistered wrapper {wrapper}");
            let mention = format!("{prefix}{wrapper}");
            let call = format!("{mention}(");
            for (name, text) in sources() {
                let squeezed = squeeze(&text);
                let calls = squeezed.matches(&call).count();
                let mentions = squeezed.matches(&mention).count();
                // Every MENTION is a call. `let get = crate::sys::termios_get;`
                // is a mention that is not one, and every later `get(...)` is a
                // call this scan cannot see.
                assert_eq!(
                    mentions, calls,
                    "{name} names {wrapper} somewhere that is not a call; it would be \
                     reachable under another name"
                );
                if callers.contains(&name.as_str()) {
                    assert!(calls > 0, "{name} never calls {wrapper}");
                } else {
                    assert_eq!(calls, 0, "{name} may not call {wrapper}");
                }
            }
            // Inside sys.rs the wrappers are reachable UNQUALIFIED, which no
            // scan above covers. Its own tests do exactly that, so the
            // production half is what gets checked — everything before the test
            // module, where the only mention may be the definition itself.
            let sys = squeeze(&source("sys.rs"));
            let production = match sys.match_indices(concat!("#[cfg(", "test)]")).next() {
                Some((at, _)) => sys.get(..at).unwrap_or(&sys),
                None => sys.as_str(),
            };
            assert_eq!(
                production.matches(&format!("{wrapper}(")).count(),
                1,
                "sys.rs calls its own {wrapper} outside its tests"
            );
        }
    }

    /// The pager BORROWS the terminal; it must never move it into a reader.
    ///
    /// A source-text assertion because the gate has no terminal, and because the
    /// failure is silent in exactly the way that matters. Rust drops locals in
    /// reverse declaration order, so a `BufReader` that OWNS the `File` closes the
    /// descriptor before the raw-mode guard restores through it; the restore then
    /// fails EBADF into a `let _`, and every interactive run ends at a shell with
    /// no echo and no line editing. Nothing about that is visible from the code at
    /// the call site, which is why it is pinned here.
    ///
    /// The capacity is part of the pin for a different reason: in raw mode a read
    /// returns whatever has been typed, so a larger buffer swallows whatever the
    /// reader typed ahead for their SHELL and discards it on exit.
    #[test]
    fn the_command_reader_borrows_the_terminal_rather_than_owning_it() {
        let less = squeeze(&source("less.rs"));
        assert_eq!(
            less.matches("BufReader::with_capacity(1,&tty)").count(),
            1,
            "the command reader must borrow the terminal, with a one-byte buffer"
        );
        assert_eq!(
            less.matches("BufReader::new(tty)").count(),
            0,
            "moving the terminal into the reader closes it before the raw-mode \
             guard can restore through it"
        );
    }

    /// Raw mode is READ BACK before it is trusted, and restored by `Drop`.
    ///
    /// Source-text assertions because neither is observable without a real
    /// terminal, which the gate does not have. Both matter more than they look:
    /// a `TCSETS` can succeed having applied only part of what was asked, and a
    /// terminal still in canonical mode is indistinguishable from one whose
    /// reader has not typed yet — the pager would simply appear to hang. And
    /// without `Drop`, every exit path that is not the happy one (`q`, EOF, a
    /// write error, a `?` three frames down) leaves the operator at a shell
    /// prompt with no echo and no line editing.
    #[test]
    fn raw_mode_is_read_back_and_restored() {
        // `match_indices` rather than the obvious lookup method: this file is
        // embedded verbatim into the recipe, and the ladder guard scans that
        // text for host-tool names the method happens to spell.
        let at = |hay: &str, what: &str| hay.match_indices(what).next().map(|(i, _)| i);
        let term = squeeze(&source("term.rs"));
        let start = at(&term, concat!("fnraw(tty:Borrowed", "Fd<'_>)"));
        assert!(start.is_some(), "term::raw must exist");
        let body = term.get(start.unwrap_or_default()..).unwrap_or_default();
        // Bounded to raw() and the readback_refusal() helper that follows it,
        // whose refusals are counted below. Left running to end-of-file, every
        // scan below would be answered by some other function — or by this
        // module's own tests, which legitimately spell all of these.
        let ends = at(body, "pubfnsize(");
        assert!(
            ends.is_some(),
            "term::size must follow raw(); the scan needs a bound"
        );
        let rest = body.get(..ends.unwrap_or(body.len())).unwrap_or_default();
        // Without a `?`: a `TCSETS` that applied part of the patch and still
        // reported failure would otherwise leave that half-raw terminal behind,
        // so the patch's own failure restores too. Where it begins is where
        // "after the terminal was patched" begins.
        let patch = concat!("sys", "::termios_set(fd,&want)");
        let set = at(rest, patch);
        let readback = at(rest, concat!("sys", "::termios_get(fd,&mutgot)"));
        // The refusal is the readback's verdict, asked of the word `raw` WROTE:
        // handed the word it read instead, the whole-word compare is a tautology.
        let refuse = at(rest, "readback_refusal(&got,&saved,lflag)");
        assert!(set.is_some(), "raw() must set the patched termios");
        assert!(
            readback.is_some(),
            "raw() must read the termios back; a partial TCSETS is silent"
        );
        assert!(
            refuse.is_some(),
            "raw() must refuse, through readback_refusal over the word it wrote, \
             a terminal that did not switch"
        );
        assert!(
            set < readback && readback < refuse,
            "the order must be set, read back, then refuse: {set:?} {readback:?} {refuse:?}"
        );
        // EVERY exit after the terminal was patched must put it back. The guard
        // that would normally do it does not exist until `raw` returns `Ok`, and
        // the caller treats `Err` as "carry on without raw mode" — so a bare `?`
        // between the `TCSETS` and the `Ok` hands back a half-raw terminal that
        // nothing owns and nobody will restore.
        let restore = concat!("sys", "::termios_set(fd,&saved)");
        let after_set = rest
            .get(set.unwrap_or_default() + patch.len()..)
            .unwrap_or_default();
        let mut cursor = 0usize;
        let mut exits = 0usize;
        for (at, _) in after_set.match_indices("returnErr(") {
            let segment = after_set.get(cursor..at).unwrap_or_default();
            assert!(
                segment.contains(restore),
                "an early return out of raw() does not restore the terminal first"
            );
            cursor = at;
            exits += 1;
        }
        assert_eq!(
            exits, 3,
            "raw() must refuse three ways — a failed patch, a failed readback, \
             and a readback `readback_refusal` refuses — each restoring the \
             terminal first"
        );
        // ...and `readback_refusal` refuses three ways: the flag word not being
        // EXACTLY the one written (not merely ICANON and ECHO clear, which a
        // zeroed word also has), the control bytes not taking, and any OTHER
        // byte moving.
        assert!(
            after_set.contains("read_u32(got,LFLAG_AT)!=lflag"),
            "the readback must compare the whole local-flag word"
        );
        assert_eq!(
            after_set.matches("returnSome(").count(),
            3,
            "readback_refusal must refuse the flag word, the control bytes and \
             any other byte"
        );
        // A `?` after the patch is an exit that skips all of the above.
        assert!(
            !after_set.contains("?;"),
            "raw() must not use `?` after patching the terminal: it returns without \
             restoring"
        );
        // The patched buffer STARTS as the kernel's own bytes. `only_the_patch_changed`
        // is the runtime guard, but it can only fire against a real terminal, which
        // the gate does not have — so the one line it depends on is pinned here.
        // Built from zeros instead, every other check still passes: a zeroed
        // c_lflag has ICANON and ECHO clear, and VMIN/VTIME are set explicitly.
        // What reaches the console is c_cflag = 0, which is B0 — a hang-up.
        assert!(
            rest.contains("letmutwant=saved;"),
            "raw() must patch the kernel's own termios, never construct one"
        );
        // The readback checks the CONTROL BYTES too, not just the flag word. A
        // TCSETS that applied ICANON/ECHO but not these leaves a terminal that
        // passes the flag check while a command read waits for several keystrokes,
        // or times out and reads EOF — which this pager treats as `q`, so it looks
        // like a pager that quits by itself.
        for slot in ["CC_AT+VMIN", "CC_AT+VTIME"] {
            assert!(
                after_set.contains(slot),
                "the readback must verify {slot}, not only the flag word"
            );
        }
        // The guard BORROWS the descriptor. It issues a syscall from `Drop` on a
        // descriptor it does not own, so a bare `RawFd` would let the terminal be
        // closed — or worse, closed and RECYCLED — before the restore reaches it.
        // With a borrow the compiler refuses that whole family; without one it is
        // a comment about declaration order.
        assert!(
            term.contains(concat!("fd:Borrowed", "Fd<'a>")),
            "Raw must borrow the terminal, not store a bare descriptor"
        );
        assert!(
            term.contains("implDropforRaw<'_>"),
            "the guard must restore the terminal in Drop, not on the happy path only"
        );
        assert!(
            term.contains(concat!(
                "sys",
                "::termios_set(self.fd.as_raw_fd(),&self.saved)"
            )),
            "Drop must write back the bytes the kernel gave us, not a reconstructed termios"
        );
    }

    /// `reset`'s repair is read back whole too, and patches the kernel's bytes.
    /// A source pin because no PTY refuses a setting, so no test can see it.
    #[test]
    fn the_reset_repair_is_read_back_whole() {
        let term = squeeze(&source("term.rs"));
        for pin in [
            concat!("letwant=sane_from(&found);sys", "::termios_set(fd,&want)?;"),
            concat!("sys", "::termios_get(fd,&mutgot)?;ifgot!=want{returnErr("),
            "letmutwant=*found;",
        ] {
            assert_eq!(term.matches(pin).count(), 1, "{pin}");
        }
    }
}
