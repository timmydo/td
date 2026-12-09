#![deny(unsafe_code)]
//! td-init — the static, dependency-free multicall behind td's boot glue: the
//! busybox applets that cannot be written in safe `std` because each one needs a
//! raw Linux syscall.
//!
//! `reboot`/`poweroff`/`halt` (`reboot(2)`), `switch_root` (`mount(MS_MOVE)` +
//! `chroot(2)`), `mount`/`umount` (`mount(2)` + `umount2(2)`), `cttyhack`
//! (`setsid(2)` + `TIOCSCTTY`), `init` (`wait4(2)`), and `hostname`
//! (`sethostname(2)` — the `-F` flag uutils lacks). `zram-swap` turns on the
//! desktop's compressed swap in RAM (`swapon(2)`, at one fixed priority).
//!
//! `secret-line` reads one line with echo off for the selector's recovery-key
//! entry, from `/dev/console` and, when that is not the VT, `/dev/tty1`,
//! whichever completes an entry first: through the `TCGETS`/`TCSETS` pair
//! `getty` already uses, `TCFLSH`, which discards what was typed before its
//! prompt, and `poll(2)`, which waits on both lines at once. The selector
//! initramfs alone links it, for the installed selector's recovery flow.
//! `console` tells which terminal `/dev/console` is; td-boot includes it too.
//!
//! `devpts` is the one applet here that needs no syscall of its own: it mounts
//! through the `mount` applet's own argv, and lives here rather than in td-util
//! because that is where the mount it composes lives.
//!
//! The sibling multicall `td-util` covers the applets that need NO syscall
//! surface and is `#![forbid(unsafe_code)]` as a result. The split is deliberate:
//! everything that can be safe lives there, and this crate's `unsafe` is confined
//! to `sys.rs` — one `syscall5` body under a scoped `#[allow]`. That is the THIRD
//! target-side unsafe exception UNSAFE.md records, after td-kexec and td-netd.
//! The `deny` above is the first line of that, not the last: `mod confinement`
//! below is what actually holds the surface to twelve syscalls and one asm body,
//! because a lint level can be demoted and the compiler cannot count syscalls.
//!
//! Dispatch is on argv[0]'s basename, the busybox/uutils convention, so a
//! `/bin/<applet> -> td-init` symlink runs that applet — including the
//! `/sbin/init` the kernel execs. An explicit `td-init <applet> [args]` form
//! covers the un-symlinked case.

mod bootmenu;
mod console;
mod cttyhack;
mod devpts;
mod devt;
mod getty;
mod halt;
mod hostname;
mod init;
mod losetup;
mod mknod;
mod mount;
mod partitions;
mod secretline;
mod switchroot;
mod syncfs;
mod sys;
mod term;
mod zramswap;

use std::io::Write;
use std::process::ExitCode;

type Applet = fn(&[String]) -> Result<u8, String>;

/// Every applet this multicall serves, paired with the function that runs it.
/// ONE table, so a name cannot exist without an arm or an arm without a name —
/// `--list`, argv[0] dispatch, and the shipped /bin symlink farm all read it.
const APPLETS: &[(&str, Applet)] = &[
    ("boot-menu", bootmenu::run),
    ("cttyhack", cttyhack::run),
    ("devpts", devpts::run),
    ("getty", getty::run),
    ("halt", halt::halt),
    ("hostname", hostname::run),
    ("init", init::run),
    ("losetup", losetup::run),
    ("mknod", mknod::run),
    ("mount", mount::mount),
    ("poweroff", halt::poweroff),
    ("reboot", halt::reboot),
    ("reread-partitions", partitions::run),
    ("secret-line", secretline::run),
    ("switch_root", switchroot::run),
    ("sync", syncfs::run),
    ("umount", mount::umount),
    ("zram-swap", zramswap::run),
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
    // `rsplit` always yields at least one item, so the fallback is unreachable;
    // `unwrap_or` states that without an `unwrap` the lint would reject.
    path.rsplit('/').next().unwrap_or(path)
}

/// Write to stdout, treating a closed reader as a clean exit. `print!`/`println!`
/// PANIC when the write fails, and Rust leaves SIGPIPE ignored, so a piped
/// `init --dry-run | head` would abort the process — which the no-panic rule
/// forbids.
pub(crate) fn emit(text: &str) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Diagnostics to stderr — for init, this IS the console log. `eprintln!` panics
/// on a failed write (and `panic = "abort"` turns that into a SIGABRT), which for
/// PID 1 means a kernel panic over an unwritable console. There is nowhere left
/// to report a failure to report a failure, so drop it.
pub(crate) fn emit_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes()).and_then(|()| err.flush());
}

fn usage() -> String {
    format!(
        "td-init: static multicall; applets: {}\n\
         usage: td-init <applet> [args]  (or invoke through a /bin/<applet> symlink)",
        names().join(" ")
    )
}

/// What an argv means. Separated from `main` because the PID-1 rule below is
/// not testable through a process that is not PID 1.
#[derive(Debug, PartialEq, Eq)]
enum Route<'a> {
    /// Run this applet, with argv from `args_from` onwards. `fallback` marks
    /// PID 1's dispatch miss routed to init, which is worth a console line
    /// because nothing in the argv asked for it.
    Applet {
        name: &'a str,
        args_from: usize,
        fallback: bool,
    },
    /// Print the applet roster.
    List,
    /// Print usage and exit 2.
    Usage,
}

/// Route an argv: argv[0]'s basename first (the busybox convention, and how the
/// kernel's `/sbin/init` arrives), then the explicit `td-init <applet>` form.
///
/// `pid1` is not a detail: every route that exits is a kernel panic there. So
/// PID 1 never reaches `List` or `Usage` — a dispatch miss becomes init, which
/// is what an `init=` naming the store path directly rather than a symlink
/// needs in order to boot at all.
fn route<'a>(argv: &'a [String], pid1: bool) -> Route<'a> {
    let prog = argv.first().map(String::as_str).unwrap_or("td-init");
    let self_name = basename(prog);
    if lookup(self_name).is_some() {
        return Route::Applet {
            name: self_name,
            args_from: 1,
            fallback: false,
        };
    }
    match argv.get(1).map(String::as_str) {
        Some(a) if lookup(a).is_some() => Route::Applet {
            name: a,
            args_from: 2,
            fallback: false,
        },
        Some("--list") if !pid1 => Route::List,
        _ if pid1 => Route::Applet {
            name: "init",
            args_from: 1,
            fallback: true,
        },
        _ => Route::Usage,
    }
}

fn main() -> ExitCode {
    // `args_os`, not `args`: the latter PANICS on a non-UTF-8 argument, and the
    // kernel command line is not obliged to be UTF-8.
    let argv: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let pid1 = std::process::id() == 1;

    let (name, args): (&str, &[String]) = match route(&argv, pid1) {
        Route::List => {
            let listing = format!("{}\n", names().join("\n"));
            return match emit(&listing) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    emit_err(&format!("td-init: {e}\n"));
                    ExitCode::from(1)
                }
            };
        }
        Route::Usage => {
            emit_err(&format!("{}\n", usage()));
            return ExitCode::from(2);
        }
        Route::Applet {
            name,
            args_from,
            fallback,
        } => {
            if fallback {
                let prog = argv.first().map(String::as_str).unwrap_or("td-init");
                emit_err(&format!(
                    "td-init: {}: no applet in argv; running as init because this is PID 1\n",
                    basename(prog)
                ));
            }
            (name, argv.get(args_from..).unwrap_or(&[]))
        }
    };

    let result = match lookup(name) {
        Some(run) => run(args),
        None => Err(format!("no such applet '{name}'")),
    };

    if let Err(msg) = &result {
        emit_err(&format!("{name}: {msg}\n"));
    }
    match outcome(&result, pid1) {
        Outcome::Exit(code) => ExitCode::from(code),
        Outcome::FailBoot => fail_boot(),
    }
}

/// What to do with an applet's return value. Every applet can return, and for
/// PID 1 a return is `main` exiting: "Attempted to kill init", a kernel panic.
/// That panic is how PID 1 fails a boot, as the deployment initramfs's own
/// refusals do. td's command line carries `panic=-1`, so the machine reboots
/// at once, and a pending deployment's spent attempt counts toward td-boot's
/// automatic rollback; only a later `panic=0` would leave the panic on screen
/// to read. switch_root's preflight still reports a bad new root before any
/// mount moves, so the cause is on the console above the panic.
///
/// No shell starts in its place. One here would be root's, on the console,
/// with no login, and root has none
/// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch).
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Exit(u8),
    /// PID 1 returned: say so and fail the boot, whatever the applet returned.
    FailBoot,
}

fn outcome(result: &Result<u8, String>, pid1: bool) -> Outcome {
    if pid1 {
        return Outcome::FailBoot;
    }
    match result {
        Ok(code) => Outcome::Exit(*code),
        Err(_) => Outcome::Exit(1),
    }
}

/// The applet's own complaint is already on the console; this line says what
/// follows it.
fn fail_boot() -> ExitCode {
    emit_err("td-init: PID 1 has nothing left to run; failing this boot\n");
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn basename_strips_every_leading_component() {
        assert_eq!(basename("/sbin/init"), "init");
        assert_eq!(basename("reboot"), "reboot");
        assert_eq!(
            basename("/td/store/abc-td-init/bin/switch_root"),
            "switch_root"
        );
        // A trailing slash yields an empty basename rather than the parent -- it
        // is not an applet, so dispatch falls through to the argv[1] form.
        assert_eq!(basename("/bin/"), "");
    }

    #[test]
    fn applet_list_is_sorted_and_unique() {
        let mut sorted = names();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, names(), "APPLETS must be sorted and duplicate-free");
    }

    /// Every listed name resolves to a callable arm — true by construction, since
    /// deleting an arm deletes its name from the same table.
    #[test]
    fn every_listed_applet_resolves_to_an_arm() {
        for n in names() {
            assert!(lookup(n).is_some(), "applet '{n}' is listed but has no arm");
        }
        assert!(lookup("nosuch").is_none());
        assert!(lookup("").is_none());
    }

    fn argv(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    fn applet<'a>(name: &'a str, args_from: usize) -> Route<'a> {
        Route::Applet {
            name,
            args_from,
            fallback: false,
        }
    }

    /// Both dispatch forms, and the un-dispatchable cases off PID 1.
    #[test]
    fn argv_routes_by_basename_then_by_the_explicit_form() {
        assert_eq!(route(&argv(&["/sbin/init"]), false), applet("init", 1));
        assert_eq!(route(&argv(&["/bin/halt", "-n"]), false), applet("halt", 1));
        assert_eq!(
            route(&argv(&["td-init", "switch_root", "/mnt"]), false),
            applet("switch_root", 2)
        );
        assert_eq!(route(&argv(&["td-init", "--list"]), false), Route::List);
        assert_eq!(route(&argv(&["td-init"]), false), Route::Usage);
        assert_eq!(route(&argv(&["td-init", "nosuch"]), false), Route::Usage);
        assert_eq!(route(&[], false), Route::Usage);
    }

    /// PID 1 has no exiting routes. `List` and `Usage` both return from `main`,
    /// and PID 1 returning is a kernel panic — so an `init=` naming the store
    /// path directly (no symlink, hence no applet basename) must still boot.
    #[test]
    fn pid_1_is_never_routed_to_something_that_exits() {
        let init = Route::Applet {
            name: "init",
            args_from: 1,
            fallback: true,
        };
        assert_eq!(
            route(&argv(&["/td/store/abc-td-init/bin/td-init"]), true),
            init
        );
        assert_eq!(route(&argv(&["td-init", "nosuch"]), true), init);
        assert_eq!(route(&argv(&["td-init", "--list"]), true), init);
        assert_eq!(route(&[], true), init);
        // A real applet still wins over the fallback, so `/sbin/init` and an
        // explicit `td-init init` are unaffected by it.
        assert_eq!(
            route(&argv(&["/sbin/init", "-f", "/etc/x"]), true),
            applet("init", 1)
        );
        assert_eq!(route(&argv(&["td-init", "init"]), true), applet("init", 2));
        // ...including the irreversible ones: an initramfs runs switch_root as
        // PID 1 and must not be turned into an init by this rule.
        assert_eq!(
            route(
                &argv(&["td-init", "switch_root", "/mnt", "/sbin/init"]),
                true
            ),
            applet("switch_root", 2)
        );
    }

    /// ...and having been routed to one, PID 1 RETURNING fails the boot, never
    /// starts a shell: `switch_root` refusing a bad new root and `init` refusing
    /// an unusable table both end here, and a shell would be root's with no
    /// login. Success is no different — an applet PID 1 ran returned, so there
    /// is nothing left to boot.
    #[test]
    fn pid_1_fails_the_boot_whatever_the_applet_returned() {
        assert_eq!(
            outcome(&Err("no init in the new root".into()), true),
            Outcome::FailBoot
        );
        assert_eq!(outcome(&Ok(0), true), Outcome::FailBoot);
        // Anywhere else the exit status is the applet's own, and an error is 1.
        assert_eq!(outcome(&Ok(0), false), Outcome::Exit(0));
        assert_eq!(outcome(&Ok(3), false), Outcome::Exit(3));
        assert_eq!(outcome(&Err("x".into()), false), Outcome::Exit(1));
    }

    /// The roster is the shipped /bin symlink farm, so a rename is a visible
    /// change to the image, not an internal one.
    #[test]
    fn the_roster_is_the_amended_eighteen() {
        assert_eq!(
            names(),
            vec![
                "boot-menu",
                "cttyhack",
                "devpts",
                "getty",
                "halt",
                "hostname",
                "init",
                "losetup",
                "mknod",
                "mount",
                "poweroff",
                "reboot",
                "reread-partitions",
                "secret-line",
                "switch_root",
                "sync",
                "umount",
                "zram-swap"
            ]
        );
    }
}

/// The unsafe confinement, asserted against the crate's own source.
///
/// The crate-root deny plus ONE scoped allow is compiler-enforced, but a SECOND
/// scoped allow would be equally compiler-legal — and widening this surface is an
/// UNSAFE.md amendment, not an edit. So the shape is asserted here too. Needles
/// are assembled with `concat!` so the literals never appear in the sources being
/// scanned, where they would count themselves.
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

    /// `cttyhack --stdin` claims a session in a fixed ORDER, and nothing but
    /// this says so: `TIOCSCTTY` before `setsid(2)` is EPERM, because a process
    /// that does not lead a session cannot acquire one's terminal. Both calls
    /// would still be "issued once" by every roster assertion in this file,
    /// and the applet would fail every time with a plausible errno.
    ///
    /// The live claim needs a PTY slave on descriptor zero, which this crate
    /// cannot create — it has no `TIOCGPTPEER`. No shipped launch names the
    /// mode now (td-term's own shell claims its session through td-pty), so
    /// this ordering check is what holds for the positive path.
    #[test]
    fn the_stdin_session_is_claimed_in_the_only_order_that_works() {
        let cttyhack = sources()
            .into_iter()
            .filter(|(path, _)| path == "cttyhack.rs")
            .map(|(_, text)| text)
            .next()
            .unwrap_or_default();
        let claim = cttyhack
            .split_once("fn claim_stdin_session()")
            .map(|(_, tail)| tail.split_once("\n}").map_or(tail, |(body, _)| body))
            .unwrap_or_default();
        // `match_indices` rather than the shorter searcher whose name is a
        // retired host tool: this file is embedded verbatim into the td-init
        // recipe, and the ladder guard rejects that bare token in any
        // WriteFile body.
        let offset = |needle: &str| claim.match_indices(needle).next().map(|(at, _)| at);
        let setsid = offset(concat!("sys::", "setsid"));
        let ctty = offset(concat!("sys::", "set_controlling_tty"));
        assert!(
            setsid.is_some() && ctty.is_some(),
            "--stdin must issue both calls itself"
        );
        assert!(setsid < ctty, "setsid(2) must precede TIOCSCTTY");
        // And it must not degrade the way the plain mode deliberately does:
        // every step of the claim propagates.
        assert_eq!(claim.matches('?').count(), 2);
        assert!(!claim.contains("emit_err"));
    }

    /// Neither PID-1 failure path reaches a shell
    /// (applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch):
    /// `main` runs cttyhack only as the applet its table names, and init names
    /// no shell or console wrapper of its own. Code only, so the fixtures the
    /// tests parse do not count.
    #[test]
    fn no_pid_1_failure_path_starts_a_shell() {
        let main = code_only(&source("main.rs"));
        assert_eq!(main.matches(concat!("cttyhack", "::run")).count(), 1);
        let init = code_only(&source("init.rs"));
        for (path, code) in [("main.rs", &main), ("init.rs", &init)] {
            for word in [
                concat!("/bin/", "td-sh"),
                concat!("::", "respawn:"),
                concat!("rescue", "()"),
            ] {
                assert!(!code.contains(word), "{path} names {word}");
            }
        }
        assert!(!main.contains(concat!("\"/bin/", "sh\"")));
        assert!(!init.contains(concat!("cttyhack", " /bin/sh")));
    }

    /// The syscalls UNSAFE.md records for this crate, with the x86_64 number
    /// each name must carry. A THIRTEENTH is a reviewed amendment; this test is
    /// what makes that more than an aspiration.
    ///
    /// The NUMBERS are pinned, not just the names: renumbering `SYS_MOUNT` to
    /// 165's neighbour would otherwise change which kernel call this crate makes
    /// while every name-based assertion still passed.
    const AMENDED: &[(&str, &str)] = &[
        ("SYS_CHROOT", "161"),
        ("SYS_IOCTL", "16"),
        ("SYS_MKNOD", "133"),
        ("SYS_MOUNT", "165"),
        ("SYS_POLL", "7"),
        ("SYS_REBOOT", "169"),
        ("SYS_SETHOSTNAME", "170"),
        ("SYS_SETSID", "112"),
        ("SYS_SWAPON", "167"),
        ("SYS_SYNC", "162"),
        ("SYS_UMOUNT2", "166"),
        ("SYS_WAIT4", "61"),
    ];

    /// `sys.rs` up to its test module. Every scan that COUNTS occurrences has to
    /// stop there: `#[cfg(test)]` code legitimately issues the wrappers and names
    /// the requests, so counting it would either red a pin that is fine or, far
    /// worse, raise the expected number and leave room for a real one.
    fn code_only(text: &str) -> String {
        match text.split_once(concat!("#[cfg(", "test)]")) {
            Some((code, _)) => code.to_string(),
            None => text.to_string(),
        }
    }

    /// Reading the directory only equals reading `main.rs` if the two agree, so
    /// assert it: a `mod` whose file the scan missed would make every assertion
    /// below vacuous for exactly the file that needed checking.
    #[test]
    fn the_scan_covers_every_module_the_crate_declares() {
        let files = sources();
        // `mod` lines from EVERY scanned file, not just the crate root: a module
        // declared one level down is still a file this crate compiles.
        let declared = scan::declared_modules(&files);
        for target in &declared {
            assert!(
                files.iter().any(|(f, _)| f == target),
                "module '{target}' is declared but was not scanned"
            );
        }
        assert_eq!(
            declared.len(),
            19,
            "expected nineteen modules beside the crate root"
        );
        // ...and nothing scanned is orphaned: a file present but declared by no
        // `mod` line is either dead or reached a way this scan does not model,
        // and either way the counts above stop meaning what they say. Matching on
        // the full relative path is what keeps a `decoy/sys.rs` from passing as
        // declared on the strength of the real `mod sys;`.
        for (path, _) in &files {
            assert!(
                path == "main.rs" || declared.iter().any(|d| d == path),
                "'{path}' was scanned but no `mod` line declares it"
            );
        }
    }

    /// `src/` holds these nineteen files and nothing else.
    ///
    /// The scan above proves every `mod` line has a file and every file has a
    /// `mod` line, which is a closed loop that says nothing about WHICH files:
    /// a `mod` line and its file added together satisfy both halves. A file
    /// list is a hole only when it is the sole authority — here the directory
    /// still supplies every byte the assertions read, and this pins the set the
    /// UNSAFE.md amendment was written against. A new module is an amendment.
    ///
    /// The second half is why the collector keeps non-`.rs` files rather than
    /// skipping them: `src/sys.inc` is invisible to a `.rs`-only scan and
    /// compiles perfectly well through the constructs refused below.
    #[test]
    fn src_holds_exactly_the_nineteen_scanned_modules() {
        let scan::Tree { rs, other } = walk();
        let paths: Vec<&str> = rs.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "bootmenu.rs",
                "console.rs",
                "cttyhack.rs",
                "devpts.rs",
                "devt.rs",
                "getty.rs",
                "halt.rs",
                "hostname.rs",
                "init.rs",
                "losetup.rs",
                "main.rs",
                "mknod.rs",
                "mount.rs",
                "partitions.rs",
                "secretline.rs",
                "switchroot.rs",
                "syncfs.rs",
                "sys.rs",
                "term.rs",
                "zramswap.rs",
            ],
            "the crate's file set changed"
        );
        assert!(
            other.is_empty(),
            "src/ holds a non-.rs file no scan here reads: {other:?}"
        );
    }

    #[test]
    fn exactly_one_scoped_allow_and_one_unsafe_block_in_the_whole_crate() {
        // Every spelling counts against the same budget of one: the outer form,
        // the inner form a new module could carry at its top, and a multi-lint
        // group with the lint somewhere in the middle of it — which a needle
        // matching only the contiguous one-lint spelling would walk past.
        assert_eq!(
            sources()
                .iter()
                .map(|(_, text)| unsafe_allows(text))
                .sum::<usize>(),
            1,
            "the crate must carry exactly ONE scoped unsafe allow (the asm body in sys.rs)"
        );
        assert_eq!(
            sources()
                .iter()
                .map(|(_, text)| unsafe_blocks(text))
                .sum::<usize>(),
            1,
            "the crate must carry exactly ONE unsafe block (the asm body in sys.rs)"
        );
        for form in ["fn", "impl", "trait"] {
            assert_eq!(
                sources()
                    .iter()
                    .map(|(_, text)| unsafe_items(text, form))
                    .sum::<usize>(),
                0,
                "no item of this form may exist in this crate: {form}"
            );
        }
        // These constructs would make the scanned text stop describing the
        // compiled crate, and every assertion here reads text. A `path`
        // attribute and `include!` pull code in from a file the directory scan
        // never sees; `macro_rules!` builds tokens that no longer appear in the
        // source, so `hidden!(unsafe)` is an unsafe block the block count cannot
        // see and a macro can expand one audited call into two. None is needed
        // here, so the whole class is refused rather than modelled.
        //
        // `path` is refused as an ATTRIBUTE NAME, not as the `#[path` spelling:
        // `#[cfg_attr(all(), path = "…")]` is the same redirect wearing a
        // condition that is always true, and it never contains `#[path`. Both
        // positions an attribute name can take are covered — first in the
        // brackets, or after a comma inside a wrapper.
        let squeezed = squeezed();
        for construct in scan::DECOUPLING {
            assert_eq!(
                squeezed.matches(construct).count(),
                0,
                "`{construct}` would decouple the compiled crate from the scanned source"
            );
        }
        assert_eq!(
            source("main.rs")
                .matches(concat!("#![deny(un", "safe_code)]"))
                .count(),
            1,
            "the crate root must deny the unsafe lint so the scoped allow is the confinement"
        );
    }

    /// The lint's LEVEL is part of the confinement, and changing it is not
    /// itself `unsafe` — so no count above sees it. A module-level
    /// `#![warn(...)]` demotes the crate root's `deny` to a warning, and the
    /// build then ACCEPTS the asm entry point below: a ninth kernel-entry
    /// `syscall` outside sys.rs, with every assertion in this module intact
    /// (demonstrated — `objdump` counted nine).
    ///
    /// So the lint is named EXACTLY twice in the whole crate: denied at the
    /// root, allowed on the one asm body. Any third mention — a re-level, a
    /// second allow, a `forbid` somewhere that reads as reassuring — reds.
    #[test]
    fn the_unsafe_lint_is_named_exactly_twice() {
        const LINT: &str = concat!("un", "safe_code");
        let mut total = 0;
        for (path, text) in sources() {
            let count = text.matches(LINT).count();
            // main.rs denies it, sys.rs allows it on the asm body. Nowhere else
            // may name it at all, at any level.
            let expected = usize::from(path == "main.rs" || path == "sys.rs");
            assert_eq!(
                count, expected,
                "'{path}' names the unsafe lint {count} time(s), expected {expected}"
            );
            total += count;
        }
        assert_eq!(total, 2, "the lint is denied once and allowed once");
    }

    /// Inline assembly has more than one entry point, and the block pin only
    /// ever saw `asm!`. `global_asm!` needs no `unsafe` block at all, emits a
    /// function the linker keeps (an `.init_array` entry runs it before main),
    /// and reaches the kernel exactly as well. Aliasing it on import also
    /// strips the `asm!` substring the pin counts.
    ///
    /// Both are closed by naming the MODULE rather than the macro: the
    /// assembly module may be named once, by the pinned block, and nowhere
    /// else — an alias has to name it too.
    #[test]
    fn the_only_route_to_inline_assembly_is_the_pinned_one() {
        let squeezed = squeezed();
        assert_eq!(
            squeezed.matches(concat!("core", "::arch")).count(),
            1,
            "the assembly module may be named only by the pinned block; an alias is a second name for the same door"
        );
        // Its other spelling, and the two macros themselves — an alias of a
        // re-export would name neither the module above nor `asm!`.
        for shut in [
            concat!("std", "::arch"),
            concat!("global_", "asm"),
            concat!("naked_", "asm"),
        ] {
            assert_eq!(
                squeezed.matches(shut).count(),
                0,
                "'{shut}' is another way into inline assembly"
            );
        }
    }

    /// The syscall numbers are declared in one place, so the roster is readable
    /// straight out of the source — name AND number.
    ///
    /// Read off the WHITESPACE-SQUEEZED source, because a line is not a unit
    /// Rust cares about: `const SYS_SYNC: usize = 162;` and a second
    /// `const SYS_SETHOSTNAME: usize = 39;` sharing one line are two items to
    /// the compiler, and the second shadows the roster's at every call site
    /// below it — `hostname -F` then issues `write(2)` with every name, number
    /// and call-site assertion here still green. Squeezed, position on a line
    /// stops existing.
    #[test]
    fn the_syscall_surface_is_the_amended_twelve() {
        const DECL: &str = concat!("const", "SYS_");
        let sys = squeeze(&source("sys.rs"));
        let mut declared = Vec::new();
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
                declared.push((format!("SYS_{name}"), number));
            }
        }
        // Nothing was dropped by the parse: an entry the loop skipped would
        // leave a roster that matches while a thirteenth declaration exists.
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
    }

    /// `TIOCSCTTY`'s argument decides whether the terminal is TAKEN from the
    /// session that holds it. It is pinned to 0 in one place and asserted from
    /// the source here because nothing else would notice a 1: a steal and a
    /// clean claim are indistinguishable to every other test in this crate.
    #[test]
    fn the_controlling_terminal_is_never_stolen() {
        let sys = source("sys.rs");
        assert!(
            sys.contains("const NO_STEAL: usize = 0;"),
            "the steal flag must stay pinned OFF"
        );
        // Exactly two mentions — one declaration, one use — so a second binding
        // that shadows the pinned 0 cannot slip in beside it. The call site
        // that passes it is pinned whole below, with the other seven.
        assert_eq!(
            sys.matches("NO_STEAL").count(),
            2,
            "the steal flag is declared once and used once"
        );
    }

    /// No ioctl REQUEST can be shadowed out from under its pin.
    ///
    /// The value pins below assert a pinned line is PRESENT; they do not bound
    /// how many bindings of that name exist, and an inner one wins. Leave the
    /// pinned line where it is, add a second `const LOOP_SET_FD` inside
    /// `attach_loop` set to `0x4c04`, and the call becomes `LOOP_SET_STATUS64`,
    /// which reads the third argument as a POINTER to a struct — a wild kernel
    /// read at the address of a file descriptor — with every other assertion in
    /// this module still green.
    ///
    /// THREE mentions each since the roster moved into the code: the
    /// declaration, the `IOCTL_REQUESTS` entry the entry point checks against,
    /// and the one wrapper that issues it. A fourth is a second binding.
    #[test]
    fn no_ioctl_request_can_be_shadowed() {
        let sys = code_only(&source("sys.rs"));
        for request in [
            "TIOCSCTTY",
            "LOOP_SET_FD",
            "TCGETS",
            "TCSETS",
            "BLKRRPART",
            "TCFLSH",
        ] {
            let mentions = sys.matches(request).count();
            assert_eq!(
                mentions, 3,
                "{request} is declared once, listed once and used once; \
                 a fourth mention shadows the pin"
            );
        }
    }

    /// The ioctl roster is exactly the amended six, by VALUE, and the entry
    /// point actually consults it.
    ///
    /// `ioctl(2)` is one syscall onto an unbounded space of operations, so the
    /// number in `rax` is not this surface — the request in `rsi` is. Pinning
    /// the numbers is half of it; the other half is that they are checked
    /// BEFORE the syscall, which is what makes a seventh request an edit to
    /// this array rather than a new call site somebody has to notice. `TCSETS`
    /// mistyped as `0x5404` is `TCSETSF`, which waits for output to drain and
    /// then DISCARDS pending input: secret-line's flush is `TCFLSH` instead,
    /// which waits on nothing, so `TCSETSF` left the roster and is refused
    /// below by name.
    #[test]
    fn the_ioctl_requests_are_the_amended_six() {
        let sys = squeeze(&code_only(&source("sys.rs")));
        for decl in [
            "constTIOCSCTTY:usize=0x540e;",
            "constLOOP_SET_FD:usize=0x4c00;",
            "constTCGETS:usize=0x5401;",
            "constTCSETS:usize=0x5402;",
            "constBLKRRPART:usize=0x125f;",
            "constTCFLSH:usize=0x540b;",
        ] {
            assert_eq!(
                sys.matches(decl).count(),
                1,
                "the pinned request {decl} changed"
            );
        }
        assert_eq!(
            sys.matches(
                "constIOCTL_REQUESTS:[usize;6]=[TIOCSCTTY,LOOP_SET_FD,TCGETS,TCSETS,BLKRRPART,TCFLSH];"
            )
            .count(),
            1,
            "the ioctl roster changed; a seventh request is an UNSAFE.md amendment"
        );
        assert_eq!(
            sys.matches("if!IOCTL_REQUESTS.contains(&request){").count(),
            1,
            "the ioctl entry point must refuse an off-roster request before issuing it"
        );
        // The refused neighbours, absent from the file entirely: `TCSETSW`
        // and `TCSETSF` wait on terminal output another process may own or
        // flow control may hold, `TIOCSWINSZ` resizes an operator's terminal,
        // `TIOCSTI` injects input into one — the classic escape from a
        // restricted session — and `TIOCGDEV`, which would name the terminal
        // behind `/dev/console`, is read from sysfs instead.
        for refused in ["TCSETSW", "TCSETSF", "TIOCSWINSZ", "TIOCSTI", "TIOCGDEV"] {
            assert_eq!(
                sys.matches(refused).count(),
                0,
                "{refused} is named in sys.rs; it is deliberately not on this surface"
            );
        }
    }

    /// All twelve calls, pinned WHOLE — every register, not just the selector.
    ///
    /// `every_syscall_call_site_uses_a_named_constant` reads argument ONE and
    /// stops. The other five are where the amendment's restrictions actually
    /// live: `ioctl` is "restricted to `TIOCSCTTY`", but that is a claim about
    /// the request register, and a different request number is a different
    /// kernel operation with the roster, the declaration pins and the selector
    /// scan all still green. Same for `reboot`'s two magics — a wrong magic is
    /// a reboot that silently does nothing — and for `mount`'s flags and data
    /// arriving from the option table rather than being composed here.
    ///
    /// Squeezed, so re-indenting a call does not red this, though the trailing
    /// comma rustfmt adds when it breaks one across lines does; the argument
    /// lists are literals but `CALL` is assembled, since main.rs may not name
    /// the raw entry point.
    #[test]
    fn every_call_site_is_pinned_whole() {
        const ARGUMENTS: &[&str] = &[
            "(SYS_REBOOT,LINUX_REBOOT_MAGIC1,LINUX_REBOOT_MAGIC2,cmd,0,0,)",
            "(SYS_SYNC,0,0,0,0,0)",
            "(SYS_MOUNT,source.as_ptr()asusize,target.as_ptr()asusize,nullable(fstype),flags,nullable(data),)",
            "(SYS_UMOUNT2,target.as_ptr()asusize,flags,0,0,0,)",
            "(SYS_CHROOT,path.as_ptr()asusize,0,0,0,0)",
            "(SYS_SETHOSTNAME,name.as_ptr()asusize,name.len(),0,0,0,)",
            "(SYS_SETSID,0,0,0,0,0)",
            "(SYS_MKNOD,path.as_ptr()asusize,mode,dev,0,0)",
            "(SYS_IOCTL,fdasusize,request,arg,0,0)",
            "(SYS_WAIT4,PID_ANY,ptr::addr_of_mut!(status)asusize,opts,0,0,)",
            "(SYS_POLL,fds.as_mut_ptr()asusize,fds.len(),NO_TIMEOUT,0,0,)",
            "(SYS_SWAPON,path.as_ptr()asusize,SWAP_FLAGS,0,0,0,)",
        ];
        // One pin per SYSCALL now: the six ioctl requests share a single entry
        // point, so what each one passes is pinned at its wrapper instead —
        // `the_ioctl_wrappers_pass_the_request_they_are_named_for`, below.
        assert_eq!(
            ARGUMENTS.len(),
            AMENDED.len(),
            "one pin per call site; ioctl's six requests share one"
        );
        let sys = squeeze(&source("sys.rs"));
        for arguments in ARGUMENTS {
            assert_eq!(
                sys.matches(&format!("{CALL}{arguments}")).count(),
                1,
                "this call's arguments changed; re-audit it and update the pin: {arguments}"
            );
        }
    }

    /// Each ioctl wrapper passes the request it is NAMED for, and the argument
    /// that request expects.
    ///
    /// With one entry point the pin above no longer sees a request number, so
    /// this is where "restricted to these six" becomes a claim about what is
    /// actually issued. The arguments matter as much as the requests:
    /// `TIOCSCTTY` reads its third register as the STEAL flag, `LOOP_SET_FD`
    /// reads it as a descriptor, the two termios calls read it as a pointer
    /// the kernel copies 36 bytes through, and `TCFLSH` as the queue to
    /// discard, pinned to the input queue alone.
    #[test]
    fn the_ioctl_wrappers_pass_the_request_they_are_named_for() {
        const CALLS: &[&str] = &[
            "ioctl(fd,TIOCSCTTY,NO_STEAL)",
            "ioctl(loop_fd,LOOP_SET_FD,backing_fdasusize)",
            "ioctl(fd,TCGETS,out.as_mut_ptr()asusize)",
            "ioctl(fd,TCSETS,termios.as_ptr()asusize)",
            "ioctl(device.as_raw_fd(),BLKRRPART,0)",
            "ioctl(fd,TCFLSH,TCIFLUSH)",
        ];
        let sys = squeeze(&source("sys.rs"));
        for call in CALLS {
            assert_eq!(
                sys.matches(call).count(),
                1,
                "this wrapper's request or argument changed; re-audit it: {call}"
            );
        }
        // Derived from the pinned declaration rather than written twice: a
        // hardcoded 4 beside a hardcoded four-element array can only fail if
        // somebody edits one and not the other, which is not the failure worth
        // catching. The roster's own length is.
        let declared = sys
            .split_once("constIOCTL_REQUESTS:[usize;")
            .and_then(|(_, rest)| rest.split_once(']'))
            .and_then(|(n, _)| n.parse::<usize>().ok());
        assert_eq!(
            Some(CALLS.len()),
            declared,
            "one wrapper per permitted request; a seventh is an UNSAFE.md amendment"
        );
    }

    /// The termios buffer is sized from the KERNEL's `struct termios`, not
    /// glibc's. `TCGETS` copies that many bytes through the pointer with no
    /// length negotiation, so a buffer sized from the wrong header is an
    /// out-of-bounds kernel write from code the compiler reads as safe — the
    /// same argument that pins td-compositor's `WINSIZE_LEN`. 36 is four flag
    /// words, `c_line`, and NCCS=19 control slots; glibc's is 60.
    #[test]
    fn the_termios_length_is_the_kernels() {
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(
            sys.matches("pubconstTERMIOS_LEN:usize=36;").count(),
            1,
            "TERMIOS_LEN must stay the kernel's 36-byte struct"
        );
        assert_eq!(
            sys.matches("const_:()=assert!(TERMIOS_LEN==4*4+1+19);")
                .count(),
            1,
            "the length must stay derived from the field layout that explains it"
        );
    }

    /// AGENTS.md confines `ioctl` by FLAG, not just by number: "restricted to
    /// TIOCSCTTY" is one constant, and editing it keeps every name and number in
    /// the roster intact — 0x540e to 0x5412 turns the terminal claim into
    /// TIOCSTI, which injects input into another session's terminal. The reboot
    /// magics are pinned for the same reason: a wrong magic is a reboot that
    /// silently does nothing.
    ///
    /// `mount(2)` used to be confined the same way — one pinned `MS_MOVE` — and
    /// the amendment that added the `mount`/`umount` applets is exactly the one
    /// that gave it the real flag word. What replaces that pin is this list:
    /// every bit the crate may set, spelled out with its value, so a mistyped
    /// `MS_NOSUID` is not a mount that silently permits setuid. Which of them
    /// any given call composes is held by the option table (see below).
    #[test]
    fn the_flags_the_syscalls_are_restricted_to_are_pinned() {
        let sys = source("sys.rs");
        for decl in [
            "pub const MS_RDONLY: usize = 0x1;",
            "pub const MS_NOSUID: usize = 0x2;",
            "pub const MS_NODEV: usize = 0x4;",
            "pub const MS_NOEXEC: usize = 0x8;",
            "pub const MS_SYNCHRONOUS: usize = 0x10;",
            "pub const MS_REMOUNT: usize = 0x20;",
            "pub const MS_NOATIME: usize = 0x400;",
            "pub const MS_NODIRATIME: usize = 0x800;",
            "pub const MS_BIND: usize = 0x1000;",
            "pub const MS_MOVE: usize = 0x2000;",
            "pub const MS_RELATIME: usize = 0x0020_0000;",
            "pub const MNT_FORCE: usize = 0x1;",
            "pub const MNT_DETACH: usize = 0x2;",
            "const TIOCSCTTY: usize = 0x540e;",
            "const LOOP_SET_FD: usize = 0x4c00;",
            "const LINUX_REBOOT_MAGIC1: usize = 0xfee1_dead;",
            "const LINUX_REBOOT_MAGIC2: usize = 0x2812_1969;",
            "pub const REBOOT_RESTART: usize = 0x0123_4567;",
            "pub const REBOOT_HALT: usize = 0xcdef_0123;",
            "pub const REBOOT_POWER_OFF: usize = 0x4321_fedc;",
        ] {
            assert_eq!(
                sys.matches(decl).count(),
                1,
                "`{decl}` is part of the amended surface and must read exactly so"
            );
        }
    }

    /// ...and `sys.rs` declares NOTHING ELSE of the kind.
    ///
    /// The pins above prove each listed bit reads as its right value. They say
    /// nothing about a FOURTEENTH constant beside them, and the flag word is a
    /// runtime parameter now rather than the frozen `MS_MOVE` the old call-site
    /// pin froze — so `pub const MS_REC: usize = 0x4000;` would satisfy every
    /// assertion here, become composable by the option table, and reach mount
    /// propagation, an operation this crate has no business performing, with
    /// the roster, the call-site pins and the naming confinement all green.
    ///
    /// This is the half of the widened confinement that lives in the source;
    /// `mount.rs` carries the other half, pinning the option table's BITS to
    /// these same constants so a bare `0x4000` in the table cannot reach the
    /// kernel either.
    #[test]
    fn the_mount_flag_roster_is_exactly_the_amended_set() {
        const EXPECTED: &[&str] = &[
            "MNT_DETACH",
            "MNT_FORCE",
            "MS_BIND",
            "MS_MOVE",
            "MS_NOATIME",
            "MS_NODEV",
            "MS_NODIRATIME",
            "MS_NOEXEC",
            "MS_NOSUID",
            "MS_RDONLY",
            "MS_RELATIME",
            "MS_REMOUNT",
            "MS_SYNCHRONOUS",
        ];
        // sys.rs alone, because main.rs's own pins above quote these
        // declarations verbatim and would count themselves.
        let sys = squeeze(&source("sys.rs"));
        let mut declared: Vec<String> = Vec::new();
        for (offset, _) in sys.match_indices("const") {
            let rest = sys.get(offset + "const".len()..).unwrap_or_default();
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.starts_with(concat!("MS", "_")) || name.starts_with(concat!("MNT", "_")) {
                declared.push(name);
            }
        }
        declared.sort();
        assert_eq!(declared, EXPECTED, "the mount-flag surface changed");
    }

    /// The two filesystem wrappers are reachable from `mount.rs` and, for the
    /// pivot's `MS_MOVE`, `switchroot.rs` — and nowhere else.
    ///
    /// `sys::mount` takes `flags: usize`, so any module that can call it can
    /// pass a numeric literal and reach an operation no option table describes.
    /// That was structurally impossible while the wrapper had no flags
    /// parameter; naming is what replaces it.
    #[test]
    fn the_filesystem_wrappers_are_called_only_from_the_two_permitted_modules() {
        for (call, permitted) in [
            (
                concat!("sys::", "mount"),
                &["mount.rs", "switchroot.rs"][..],
            ),
            (concat!("sys::", "umount"), &["mount.rs"][..]),
            // `attach_loop` takes two raw descriptors, so any module that can
            // call it can bind an arbitrary open file to an arbitrary loop
            // device. One caller is what keeps the read-back below meaningful.
            (concat!("sys::", "attach_loop"), &["losetup.rs"][..]),
            (
                concat!("sys::", "reread_partitions"),
                &["partitions.rs"][..],
            ),
            // `mknod` takes `mode`, whose top bits are the node TYPE and so choose
            // the driver class. A caller outside `mknod.rs` could compose a
            // character node and skip the readback that makes this applet safe.
            (concat!("sys::", "mknod"), &["mknod.rs"][..]),
            // The one swap the machine has; any other caller could turn swap on
            // over a device that writes to storage.
            (concat!("sys::", "swapon"), &["zramswap.rs"][..]),
            // The two termios wrappers pass a pointer the kernel reads or writes
            // 36 bytes through, and `term.rs` is the only module that knows what
            // those bytes mean. A caller elsewhere could write a buffer it
            // composed itself — the "never constructs a termios" rule is a
            // property of that one module, so it has to be the only one.
            (concat!("sys::", "termios_get"), &["term.rs"][..]),
            (concat!("sys::", "termios_set"), &["term.rs"][..]),
            (concat!("sys::", "termios_flush_input"), &["term.rs"][..]),
            // The wait passes the kernel a pointer it writes `revents` back
            // through; `term.rs` composes it from lines secret-line holds.
            (concat!("sys::", "poll"), &["term.rs"][..]),
            (concat!("sys::", "PollFd"), &["term.rs"][..]),
            (concat!("sys::", "POLL"), &["term.rs"][..]),
            // Claiming a terminal decides which session can be signalled from a
            // keyboard. Two applets do it, for opposite reasons — cttyhack
            // degrades without one, getty refuses to continue.
            (
                concat!("sys::", "set_controlling_tty"),
                &["cttyhack.rs", "getty.rs"][..],
            ),
            // The ioctl entry point itself: reachable from NO module. It takes a
            // raw request and a raw argument, so a caller outside `sys.rs` could
            // pass a numeric literal — which `IOCTL_REQUESTS.contains` accepts
            // as readily as a named constant — and a buffer it composed itself,
            // defeating "term.rs is the only module that knows what a termios
            // byte means" one level below where that is asserted.
            (concat!("sys::", "ioctl"), &[][..]),
        ] {
            for (path, text) in sources() {
                if path == "sys.rs" || path == "main.rs" || permitted.contains(&path.as_str()) {
                    continue;
                }
                assert_eq!(
                    text.matches(call).count(),
                    0,
                    "'{path}' calls {call}; only {permitted:?} may"
                );
            }
        }
        // A NAMED import defeats it the same way a glob does: `use
        // crate::sys::attach_loop;` then a bare `attach_loop(...)` matches
        // nothing the loop above looks for. No module but the permitted ones
        // may import out of `sys` at all, so every reach is qualified and
        // therefore visible.
        for (path, text) in sources() {
            if path == "sys.rs" || path == "main.rs" {
                continue;
            }
            let squeezed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            // Whitespace is already squeezed out of the text, so these forms
            // carry none either — `use crate::sys as raw` becomes
            // `usecrate::sysas`, and a pattern with a space in it would match
            // nothing at all while looking like it did.
            for form in [
                concat!("use", "crate::sys::"),
                concat!("use", "super::sys::"),
                concat!("use", "crate::sysas"),
                concat!("use", "super::sysas"),
            ] {
                assert_eq!(
                    squeezed.matches(form).count(),
                    0,
                    "'{path}' imports out of the syscall module ('{form}'); every reach \
                     must be spelled `sys::<wrapper>` where the caller scan can see it"
                );
            }
        }
        // A glob import would name neither wrapper and defeat the scan above.
        assert_eq!(
            squeezed().matches(concat!("sys::", "*")).count(),
            0,
            "a glob import of the syscall module hides which wrappers a caller reaches"
        );
    }

    /// Where a mount flag may be NAMED. The pins above say what each bit is
    /// worth; this says who may compose one, which is the half that decides
    /// what the kernel is actually asked to do.
    ///
    /// `mount.rs` is entitled to all of them: the option table every `-o` word
    /// routes through, the `-r`/`-w` shorthands for the bit that table already
    /// owns, and `umount -r`'s read-only remount. `switch_root` is entitled to
    /// exactly `MS_MOVE`, twice: the API-mount move and the root move. Anywhere
    /// else, a flag word would be a mount operation no table describes and no
    /// `-o` spelling can reach.
    #[test]
    fn the_mount_flag_names_are_confined_to_the_table_that_composes_them() {
        const MS: &str = concat!("MS", "_");
        const MNT: &str = concat!("MNT", "_");
        for (path, text) in sources() {
            match path.as_str() {
                // Declares them; and main.rs pins them, just above.
                "sys.rs" | "main.rs" | "mount.rs" => {}
                "switchroot.rs" => {
                    assert_eq!(
                        text.matches(MS).count(),
                        2,
                        "switch_root moves two mounts and may name no other flag"
                    );
                    assert_eq!(
                        text.matches(MNT).count(),
                        0,
                        "switch_root never unmounts — it moves and frees"
                    );
                }
                _ => assert_eq!(
                    text.matches(MS).count() + text.matches(MNT).count(),
                    0,
                    "'{path}' composes a mount flag; only mount.rs's option table may"
                ),
            }
        }
    }

    /// `reboot(2)`'s command word decides what the call DOES, and the wrapper
    /// takes it as a plain `usize` from its caller — so the roster's "reboot is
    /// issued once" says nothing about which of its operations. The crate may
    /// name exactly five of them: the three commands the applets implement, and
    /// the two magics. A sixth would be a new kernel operation (KEXEC boots a
    /// different kernel; CAD_ON hands Ctrl-Alt-Del to the BIOS) reached through
    /// an audited wrapper with every other assertion here green.
    #[test]
    fn only_the_three_reboot_commands_are_named() {
        const PREFIX: &str = concat!("REB", "OOT_");
        let allowed = ["RESTART", "HALT", "POWER_OFF", "MAGIC1", "MAGIC2"];
        let squeezed = squeezed();
        for (offset, _) in squeezed.match_indices(PREFIX) {
            let rest = squeezed.get(offset + PREFIX.len()..).unwrap_or_default();
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            assert!(
                allowed.contains(&name.as_str()),
                "this crate names a reboot operation it does not implement: {PREFIX}{name}"
            );
        }
    }

    /// Safe `std` reaches some of these kernel calls too, and the amendment is
    /// about the RAW surface — `std` is trusted, so this module does not police
    /// it in general. `chroot` is the exception worth naming: `std` has one, and
    /// a second path to a syscall the roster lists would make "chroot is issued
    /// exactly once" read as a claim about the binary when it is a claim about
    /// `sys.rs`. One route, so the two agree.
    #[test]
    fn the_rostered_syscalls_have_no_second_route_through_std() {
        assert_eq!(
            squeezed().matches(concat!("fs::", "chroot")).count(),
            0,
            "use sys::chroot, the audited wrapper, not std's"
        );
    }

    /// The raw-syscall entry point, assembled rather than written out: the test
    /// below asserts the name appears in NO source but `sys.rs`, and this file
    /// is one of the sources it scans.
    const CALL: &str = concat!("sys", "call5");

    /// Every call site selects its syscall through one of the eight named
    /// constants. Without this the roster above is only a claim about
    /// declarations: a bare `(999, ...)` would reach an unaudited kernel call
    /// while leaving every constant untouched.
    #[test]
    fn every_syscall_call_site_uses_a_named_constant() {
        let text = source("sys.rs");
        let text = text.as_str();
        let mut sites = 0usize;
        let mut mentions = 0usize;
        let mut selected: Vec<String> = Vec::new();
        // The gap before the paren is whitespace to the compiler, so a call
        // spelled with one is a call like any other — and one a needle ending
        // in `(` never sees.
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
                "called with '{selector}', which is not one of the amended twelve"
            );
            // The constant must BE the argument, not the start of an expression:
            // `SYS_REBOOT - 130` selects getpid(2) while spelling an audited
            // name, so the next thing after it has to be the comma.
            let rest = after.get(selector.len()..).unwrap_or("").trim_start();
            assert!(
                rest.starts_with(','),
                "the selector must be '{selector}' itself, not an expression built from it"
            );
            selected.push(selector);
        }
        // Each of the twelve exactly once, ioctl included: its six permitted
        // requests share ONE entry point, so the request register is pinned at
        // the six wrappers rather than here. Membership alone would let every
        // site name SYS_REBOOT while a wrapper quietly issued a different call
        // than the one it is named for; spelling the expected multiset out
        // keeps that closed while the roster widens.
        selected.sort();
        let mut roster: Vec<String> = AMENDED.iter().map(|(n, _)| (*n).to_string()).collect();
        roster.sort();
        assert_eq!(
            selected, roster,
            "each amended syscall is issued exactly once"
        );
        // One call per wrapper: reboot, sync, mount, umount2, chroot,
        // sethostname, setsid, mknod, ioctl, wait4, poll, swapon.
        assert_eq!(sites, 12, "expected exactly twelve call sites");
        // ...and the definition, and NOTHING else. The loop skips any mention
        // not followed by `(`, which is the function ITEM: bind it once and
        // every later call goes through a name this scan does not know.
        assert_eq!(
            mentions,
            sites + 1,
            "mentioned somewhere that is not one of the twelve calls or its definition"
        );
    }

    #[test]
    fn partition_reread_borrows_the_opened_device_and_has_one_applet_caller() {
        let sys = squeeze(&code_only(&source("sys.rs")));
        assert!(sys.contains("pubfnreread_partitions(device:&File)->io::Result<()>{ioctl(device.as_raw_fd(),BLKRRPART,0)}"));
        let applet = squeeze(&code_only(&source("partitions.rs")));
        assert_eq!(
            applet
                .matches(concat!("sys::", "reread_partitions(&disk)"))
                .count(),
            1
        );
        assert!(applet.contains("constO_NONBLOCK:i32=0o4000;"));
        assert!(applet.contains("constO_NOFOLLOW:i32=0o400000;"));
        assert!(applet.contains(
            "OpenOptions::new().read(true).custom_flags(O_NONBLOCK|O_NOFOLLOW).open(path)?"
        ));
        assert!(applet.contains(
            "letbefore=fs::symlink_metadata(path)?;if!before.file_type().is_block_device()"
        ));
        assert!(applet.contains("letopened=file.metadata()?;if!opened.file_type().is_block_device()||(before.dev(),before.ino(),before.rdev())!=(opened.dev(),opened.ino(),opened.rdev())"));
    }

    #[test]
    fn boot_menu_has_only_the_fixed_console_and_existing_termios_boundary() {
        let applet = squeeze(&code_only(&source("bootmenu.rs")));
        assert!(!applet.contains("sys::"));
        assert!(applet.contains("constCONSOLE:&str=\"/dev/console\";"));
        assert!(applet.contains("constVT:&str=\"/dev/tty1\";"));
        assert!(applet.contains("constTIMEOUT:Duration=Duration::from_secs(15);"));
        assert!(applet.contains("constO_NOCTTY:i32=0o400;"));
        assert!(applet.contains("constO_NONBLOCK:i32=0o4000;"));
        assert_eq!(applet.matches("OpenOptions::new()").count(), 1);
        assert!(applet.contains("OpenOptions::new().read(true).write(true).custom_flags(O_NOCTTY|O_NONBLOCK).open(path)"));
        assert!(applet.contains("console::read(Path::new(console::ACTIVE)).vt_is_second()"));
        assert!(applet.contains("term::menu("));
        assert!(applet.contains("term::put_back("));
    }

    /// `secret-line` reaches its lines only through `term.rs`, whose
    /// readback refuses to read under echo, and its secret has one sink: the
    /// duplicated pipe. A `sys::` reach would skip the readback; std's stdout
    /// (`emit`, the print macros) keeps an unzeroed buffer and writes to
    /// whatever stdout is, pipe or not. Its lines are the two fixed names,
    /// opened `O_NOCTTY|O_NONBLOCK`, and its session runs in the specified
    /// order: every line saved before any is silenced, the prompt queued only
    /// after, and every line restored, then every line flushed, the one read
    /// included, before the newline is tried and the entry allowed to stand.
    /// A failed restore never skips a flush: both go through
    /// `term::put_back` or `finish`'s separate loops.
    #[test]
    fn the_secret_line_reaches_its_lines_through_term_and_writes_one_pipe() {
        let applet = squeeze(&code_only(&source("secretline.rs")));
        assert_eq!(
            applet.matches(concat!("sys", "::")).count(),
            0,
            "secret-line must reach the terminal through term.rs alone"
        );
        assert!(applet.contains("constCONSOLE:&str=\"/dev/console\";"));
        assert!(applet.contains("constVT:&str=\"/dev/tty1\";"));
        assert!(applet.contains("constO_NOCTTY:i32=0o400;"));
        assert!(applet.contains("constO_NONBLOCK:i32=0o4000;"));
        assert_eq!(applet.matches("OpenOptions::new()").count(), 1);
        assert!(applet.contains(
            "OpenOptions::new().read(true).write(true).custom_flags(O_NOCTTY|O_NONBLOCK).open(path)"
        ));
        assert!(applet.contains("ifconsole.vt_is_second(){&[CONSOLE,VT]}else{&[CONSOLE]}"));
        assert!(applet.contains("line_names(console::read(Path::new(console::ACTIVE)))"));
        assert!(applet.contains("constLINE_MAX:usize=256;"));
        assert!(applet.contains("constRECORD_MAX:usize=4096;"));
        assert!(applet.contains("Some(EIO|ENXIO|EBADF)"));
        assert!(applet.contains("constEIO:i32=5;constENXIO:i32=6;constEBADF:i32=9;"));
        assert_eq!(applet.matches(concat!("io::", "stdout()")).count(), 1);
        assert!(applet.contains(concat!(
            "io::stdout().as_fd().try_clone_to_owned()",
            ".map_err(|e|format!(\"stdout:{e}\"))?;require_pipe(File::from(fd))"
        )));
        for sink in [
            concat!("crate::", "emit("),
            concat!("print", "!"),
            concat!("println", "!"),
            concat!("write", "!"),
            concat!("std", "out().lock"),
        ] {
            assert_eq!(applet.matches(sink).count(), 0, "secret-line names {sink}");
        }
        // The line is written once, after the session restored the lines.
        assert_eq!(applet.matches("record.as_bytes()").count(), 1);
        let body = |from: &str, to: &str| {
            applet
                .split_once(from)
                .and_then(|(_, rest)| rest.split_once(to))
                .map(|(body, _)| body.to_string())
                .unwrap_or_default()
        };
        let at = |text: &str, needle: &str| text.match_indices(needle).next().map(|(i, _)| i);
        let prepare = body("fnprepare<", "fnno_line(");
        let (save, silence, prompt) = (
            at(&prepare, "term::save(&mutline)"),
            at(&prepare, "term::silence(&mutline,&settings)"),
            at(&prepare, "line.queue.extend_from_slice(prompt.as_bytes());"),
        );
        assert!(
            save.is_some() && save < silence && silence < prompt,
            "save every line, silence each, then queue the prompt: {prepare}"
        );
        let finish = body("fnfinish<", "fnpiped_stdout(");
        let (restore, flush, newline, stands) = (
            at(&finish, "term::restore(&mutline.line,&line.saved)"),
            at(&finish, "term::flush(&mutline.line)"),
            at(&finish, "line.line.write(b\"\\n\")"),
            at(&finish, "returnentry;"),
        );
        assert!(
            restore.is_some() && restore < flush && flush < newline && newline < stands,
            "restore, flush every line, newline, then the entry: {finish}"
        );
        assert!(
            !finish.contains("continue;"),
            "no line skips its flush: {finish}"
        );
        assert!(!applet.contains(".and_then(|()|term::flush("));
        assert!(applet.contains("term::put_back(&mutgone.line,&gone.saved)"));
    }

    /// `TCFLSH` discards pending input and waits on nothing. Its wrapper is
    /// reached only through `term::Kernel`, and `term::flush` is its one
    /// caller there, used by `silence` after its readback and by secret-line
    /// after a restore. getty never flushes this way.
    #[test]
    fn the_input_flush_is_reached_through_term_alone() {
        let term = squeeze(&code_only(&source("term.rs")));
        assert_eq!(
            term.matches(concat!("sys::", "termios_flush_input("))
                .count(),
            1
        );
        assert!(term.contains(concat!(
            "fnflush_input(&mutself)->io::Result<()>{",
            "sys::termios_flush_input(self.fd)}"
        )));
        assert_eq!(term.matches(".flush_input()").count(), 1);
        assert!(term.contains("letsilenced=apply(line,&want).and_then(|()|flush(line));"));
        let getty = squeeze(&code_only(&source("getty.rs")));
        assert_eq!(getty.matches("flush_input").count(), 0);
        let sys = squeeze(&code_only(&source("sys.rs")));
        assert!(sys.contains("constTCIFLUSH:usize=0;"));
        assert_eq!(
            sys.matches("TCIFLUSH").count(),
            2,
            "the flush's argument is declared once and used once"
        );
    }

    /// `poll(2)`'s one wrapper, pinned whole: one or two descriptors, each
    /// borrowed from a line the caller holds, events composed here alone as
    /// `POLLIN` or `POLLIN|POLLOUT`, no timeout, and the kernel's 8-byte
    /// `struct pollfd`, which it writes `revents` back through, pinned by
    /// size as `TERMIOS_LEN` is. `term::wait` is its one caller.
    #[test]
    fn the_wait_is_pinned_whole() {
        let sys = squeeze(&code_only(&source("sys.rs")));
        for pinned in [
            "pubconstPOLLIN:i16=0x1;",
            "pubconstPOLLOUT:i16=0x4;",
            "pubconstPOLLERR:i16=0x8;",
            "pubconstPOLLHUP:i16=0x10;",
            "pubconstPOLLNVAL:i16=0x20;",
            "#[repr(C)]pubstructPollFd<'a>{fd:i32,events:i16,revents:i16,line:PhantomData<BorrowedFd<'a>>,}",
            "pubconstPOLLFD_LEN:usize=8;",
            "const_:()=assert!(POLLFD_LEN==4+2+2);",
            "const_:()=assert!(std::mem::size_of::<PollFd<'static>>()==POLLFD_LEN);",
            "pubfnnew(line:BorrowedFd<'a>,queued:bool)->PollFd<'a>{PollFd{fd:line.as_raw_fd(),events:ifqueued{POLLIN|POLLOUT}else{POLLIN},revents:0,line:PhantomData,}}",
            "constPOLL_LINES:usize=2;",
            "constNO_TIMEOUT:usize=-1isizeasusize;",
            "pubfnpoll(fds:&mut[PollFd<'_>])->io::Result<usize>{iffds.is_empty()||fds.len()>POLL_LINES{returnErr(io::Error::from_raw_os_error(EINVAL));}",
        ] {
            assert_eq!(sys.matches(pinned).count(), 1, "the wait changed: {pinned}");
        }
        for (name, uses) in [("POLL_LINES", 2), ("NO_TIMEOUT", 2), (",events:", 2)] {
            assert_eq!(sys.matches(name).count(), uses, "{name}");
        }
        let term = squeeze(&code_only(&source("term.rs")));
        assert_eq!(term.matches(concat!("sys::", "poll(")).count(), 1);
        assert_eq!(term.matches(concat!("sys::", "PollFd::new(")).count(), 1);
    }

    /// `swapon(2)` is pinned whole: the flag word by value, the wrapper's
    /// signature and body, and its one call, on the one device. The priority
    /// in the flags is the one `zramswap.rs` reads back from `/proc/swaps`.
    #[test]
    fn the_swap_is_pinned_whole() {
        let sys = squeeze(&code_only(&source("sys.rs")));
        for pinned in [
            "constSWAP_FLAGS:usize=0x8000|100;",
            concat!(
                "pubfnswapon(path:&CStr)->io::Result<()>{check(sys",
                "call5(SYS_SWAPON,path.as_ptr()asusize,SWAP_FLAGS,0,0,0,)).map(|_|())}"
            ),
        ] {
            assert_eq!(sys.matches(pinned).count(), 1, "swapon changed: {pinned}");
        }
        assert_eq!(sys.matches("SWAP_FLAGS").count(), 2);
        let zram = squeeze(&code_only(&source("zramswap.rs")));
        assert_eq!(zram.matches(concat!("sys::", "swapon(")).count(), 1);
        assert_eq!(
            zram.matches(concat!("sys::", "swapon(DEVICE_C)")).count(),
            1
        );
        assert_eq!(
            zram.matches("constDEVICE_C:&CStr=c\"/dev/zram0\";").count(),
            1
        );
        assert_eq!(zram.matches("DEVICE_C").count(), 2);
        assert_eq!(zram.matches("constPRIORITY:i32=100;").count(), 1);
    }

    /// `console.rs` is compiled into td-boot as well, by `#[path]`: it reads
    /// sysfs with std and reaches nothing in `sys`.
    #[test]
    fn the_console_identity_is_std_alone() {
        let console = squeeze(&code_only(&source("console.rs")));
        assert_eq!(console.matches(concat!("sys", "::")).count(), 0);
        assert_eq!(console.matches(concat!("crate", "::")).count(), 0);
        assert!(console.contains("pubconstACTIVE:&str=\"/sys/class/tty/console/active\";"));
        assert!(console.contains("pubconstACTIVE_MAX:usize=4096;"));
        assert!(console.contains("Some(b\"tty0\"|b\"tty1\")=>Console::Vt,"));
    }

    /// The ioctl entry point has EXACTLY the six call sites pinned above, and
    /// the roster it checks against has exactly one binding.
    ///
    /// This guards the value-pinned request claim. When the roster had four
    /// entries, a reviewer demonstrated the escape: redeclare `IOCTL_REQUESTS`
    /// INSIDE `fn ioctl` with an extra literal entry, add a wrapper passing
    /// that literal, and the whole crate stayed green — the outer roster line
    /// is still present, each name still appears three times, and the new
    /// request appears nowhere as a NAME.
    ///
    /// Two counts close it, mirroring what `syscall5` already gets: the call
    /// sites are bounded (definition plus one per permitted request, each of
    /// them pinned whole above), and `IOCTL_REQUESTS` is bounded to its
    /// declaration and its single use, the way `NO_STEAL` is.
    #[test]
    fn the_ioctl_roster_cannot_be_widened_from_inside_the_entry_point() {
        let sys = squeeze(&code_only(&source("sys.rs")));
        assert_eq!(
            sys.matches("ioctl(").count(),
            7,
            "sys.rs must hold the ioctl definition and exactly six calls — one \
             per permitted request, each pinned whole above; a seventh call site \
             can pass a literal the name-based pins cannot see"
        );
        assert_eq!(
            sys.matches("IOCTL_REQUESTS").count(),
            2,
            "the roster is declared once and consulted once; a second binding \
             inside the entry point shadows the pinned one"
        );
    }

    /// The ioctl entry point is PRIVATE, pinned the way the raw one below is.
    ///
    /// Module privacy is what confines it, and privacy is a one-word edit the
    /// compiler stops enforcing the moment somebody makes it `pub`. The caller
    /// scan above then says nothing: it proves no module NAMES `sys::ioctl`
    /// today, not that none could. With the roster checked inside this function,
    /// a `pub` on it would put every one of the four requests — and any buffer a
    /// caller cared to compose — one qualified call away from any module.
    #[test]
    fn the_ioctl_entry_point_is_private_to_its_module() {
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(
            sys.matches("fnioctl(fd:RawFd,request:usize,arg:usize)")
                .count(),
            1,
            "the ioctl entry point's signature changed; re-audit and update the pin"
        );
        assert_eq!(
            sys.matches("pubfnioctl").count(),
            0,
            "the ioctl entry point must stay private to sys.rs"
        );
    }

    /// The raw entry point is private to `sys.rs`, and the module header says so
    /// — "its confinement is module privacy plus the typed wrappers being
    /// its only callers". Nothing checked it: the scan above reads `sys.rs`
    /// alone, so exporting the function and calling it from another module put
    /// a ninth syscall in the binary with all eight audited sites intact.
    #[test]
    fn the_raw_entry_point_is_private_to_its_module() {
        // Pinned to the scoped allow that immediately precedes it, which is
        // both stricter and more honest than a leading newline: `pub` split
        // onto the line above satisfies "\nfn", and squeezing makes the line
        // irrelevant anyway. The allow is unique (asserted above), so this
        // fixes the definition's visibility as the empty one.
        let sys = squeeze(&source("sys.rs"));
        assert_eq!(
            sys.matches(&format!(
                "{}{CALL}(",
                concat!("#[allow(un", "safe_code)]fn")
            ))
            .count(),
            1,
            "the raw entry point must be the item under the scoped allow, with no visibility"
        );
        for (path, text) in sources() {
            if path == "sys.rs" {
                continue;
            }
            assert_eq!(
                text.matches(CALL).count(),
                0,
                "'{path}' names the raw entry point; only sys.rs may"
            );
        }
    }

    /// The one permitted `unsafe` block is a REGION, and counting tokens inside
    /// it never bounds it: a second `asm!`, a second instruction in the SAME
    /// `asm!` ("syscall", "syscall"), or a raw pointer dereference all fit
    /// without changing any count — and `#[inline]` then multiplies whatever
    /// was added across all eight wrappers. So the block is pinned WHOLE.
    ///
    /// Compared with whitespace squeezed out, which makes the pin immune to
    /// reformatting and to every respelling that hid code from earlier
    /// revisions of these scans. Assembled from fragments because main.rs is
    /// itself scanned, and a literal here would be a second block and a second
    /// instruction to the assertions above.
    #[test]
    fn the_confined_block_is_pinned_whole() {
        const BLOCK: &str = concat!(
            "un",
            "safe{core",
            "::arch::a",
            "sm!(\"syscall\",inlateout(\"rax\")nasisize=>ret,",
            "in(\"rdi\")a1,in(\"rsi\")a2,in(\"rdx\")a3,in(\"r10\")a4,in(\"r8\")a5,",
            "out(\"rcx\")_,out(\"r11\")_,options(nostack),);}"
        );
        let squeezed = squeezed();
        assert_eq!(
            squeezed.matches(BLOCK).count(),
            1,
            "the confined block's body changed; re-audit it and update this pin"
        );
        // ...and no inline assembly anywhere else in the crate.
        assert_eq!(
            squeezed.matches(concat!("a", "sm!")).count(),
            1,
            "exactly one inline-assembly invocation may exist in this crate"
        );
    }
}
