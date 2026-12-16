//! td-profiler continuously records system-wide user-mode CPU samples and
//! produces deterministic local reports suitable for offline human or agent
//! review. The normative contract is ../DESIGN.md.
#![deny(unsafe_code)]

mod collector;
mod contract;
mod cpuset;
mod dwarf;
mod event;
mod evidence;
mod index;
mod json;
mod perf;
mod raw;
mod report;
mod state;
mod symbol;
#[allow(unsafe_code)]
mod sys;
mod topology;

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    match run(env::args_os().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "td-profiler: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: Vec<OsString>) -> Result<(), String> {
    let Some(command) = arguments.first().and_then(|value| value.to_str()) else {
        return Err(usage());
    };
    match command {
        "collect" => collector::run(parse_collect(arguments.get(1..).unwrap_or_default())?),
        "report" => report_command(arguments.get(1..).unwrap_or_default()),
        "index" => index_command(arguments.get(1..).unwrap_or_default()),
        "evidence" => evidence_command(arguments.get(1..).unwrap_or_default()),
        "probe" => probe(),
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            Ok(())
        }
        _ => Err(usage()),
    }
}

fn index_command(arguments: &[OsString]) -> Result<(), String> {
    let root = arguments.first().ok_or_else(usage).map(PathBuf::from)?;
    let output = arguments.get(1).ok_or_else(usage).map(PathBuf::from)?;
    let (registry, items) = index_exclusions(arguments.get(2..).unwrap_or_default())?;
    let mut exclusions = match registry {
        Some((registry, roots)) => index::registry_exclusions(&root, &registry, &roots)?,
        None => Vec::new(),
    };
    exclusions.extend(items);
    index::build(&root, &output, &exclusions)
}

/// An application registry, given at most once, and any number of named
/// store items whose objects the index leaves out. `index::build` holds
/// every exclusion to one canonical /td/store child.
type IndexExclusions = (Option<(PathBuf, PathBuf)>, Vec<PathBuf>);

fn index_exclusions(arguments: &[OsString]) -> Result<IndexExclusions, String> {
    let mut registry = None;
    let mut items = Vec::new();
    let mut at = 0usize;
    while at < arguments.len() {
        let option = arguments
            .get(at)
            .and_then(|value| value.to_str())
            .ok_or("index option is not UTF-8")?;
        at = at.saturating_add(1);
        match option {
            "--exclude-registry" if registry.is_none() => {
                let path = PathBuf::from(take(arguments, &mut at, option)?);
                let roots = PathBuf::from(take(arguments, &mut at, option)?);
                registry = Some((path, roots));
            }
            "--exclude-store-item" => items.push(PathBuf::from(take(arguments, &mut at, option)?)),
            _ => {
                return Err(
                    "index accepts only --exclude-registry REGISTRY APPLICATION_ROOTS (once) \
                     and --exclude-store-item STORE_ITEM"
                        .into(),
                )
            }
        }
    }
    Ok((registry, items))
}

fn evidence_command(arguments: &[OsString]) -> Result<(), String> {
    let root = arguments.first().ok_or_else(usage).map(PathBuf::from)?;
    let mut timeout = Duration::from_secs(30);
    let mut attribution_timeout = None;
    let mut uid = None;
    let mut gid = None;
    let mut attribution_cmdline_token = None;
    let mut at = 1usize;
    while at < arguments.len() {
        let option = arguments
            .get(at)
            .and_then(|value| value.to_str())
            .ok_or("evidence option is not UTF-8")?;
        at = at.saturating_add(1);
        match option {
            "--timeout-secs" => {
                timeout = Duration::from_secs(number(take(arguments, &mut at, option)?, option)?);
            }
            "--attribution-timeout-secs" => {
                attribution_timeout = Some(Duration::from_secs(number(
                    take(arguments, &mut at, option)?,
                    option,
                )?));
            }
            "--uid" => uid = Some(number(take(arguments, &mut at, option)?, option)?),
            "--gid" => gid = Some(number(take(arguments, &mut at, option)?, option)?),
            "--attribution-cmdline-token" => {
                attribution_cmdline_token = Some(text(take(arguments, &mut at, option)?, option)?);
            }
            other => return Err(format!("unknown evidence option {other}")),
        }
    }
    evidence::wait(
        &root,
        timeout,
        attribution_timeout,
        uid.ok_or("evidence requires --uid")?,
        gid.ok_or("evidence requires --gid")?,
        attribution_cmdline_token.as_deref(),
    )
}

fn parse_collect(arguments: &[OsString]) -> Result<collector::Config, String> {
    collect_options(arguments, td_power::t14s())
}

fn collect_options(arguments: &[OsString], t14s: bool) -> Result<collector::Config, String> {
    let (current_uid, current_gid) = current_credentials()?;
    let mut config = collector::Config {
        root: PathBuf::from(collector::DEFAULT_ROOT),
        index: Some(PathBuf::from(collector::DEFAULT_INDEX)),
        deployment: "unknown".into(),
        // Direct target recipes invoke rustc without Cargo's package
        // environment; host Cargo still supplies the same literal here.
        profiler_build: option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0").into(),
        uid: current_uid,
        gid: current_gid,
        rate_hz: if t14s { 19 } else { collector::DEFAULT_RATE_HZ },
        duration: Duration::from_secs(collector::DEFAULT_DURATION_SECS),
        once: false,
    };
    let mut at = 0usize;
    while at < arguments.len() {
        let option = arguments
            .get(at)
            .and_then(|value| value.to_str())
            .ok_or("collect option is not UTF-8")?;
        at = at.saturating_add(1);
        match option {
            "--once" => config.once = true,
            "--no-object-index" => config.index = None,
            "--root" => config.root = PathBuf::from(take(arguments, &mut at, option)?),
            "--object-index" => {
                config.index = Some(PathBuf::from(take(arguments, &mut at, option)?));
            }
            "--deployment" => config.deployment = text(take(arguments, &mut at, option)?, option)?,
            "--profiler-build" => {
                config.profiler_build = text(take(arguments, &mut at, option)?, option)?;
            }
            "--uid" => config.uid = number(take(arguments, &mut at, option)?, option)?,
            "--gid" => config.gid = number(take(arguments, &mut at, option)?, option)?,
            "--rate-hz" => config.rate_hz = number(take(arguments, &mut at, option)?, option)?,
            "--duration-secs" => {
                let seconds: u64 = number(take(arguments, &mut at, option)?, option)?;
                config.duration = Duration::from_secs(seconds);
            }
            "--duration-ms" => {
                let millis: u64 = number(take(arguments, &mut at, option)?, option)?;
                config.duration = Duration::from_millis(millis);
            }
            _ => return Err(format!("unknown collect option {option}\n{}", usage())),
        }
    }
    Ok(config)
}

fn report_command(arguments: &[OsString]) -> Result<(), String> {
    let capture = arguments.first().ok_or_else(usage).map(PathBuf::from)?;
    let (index, expected) = match arguments.get(1).and_then(|value| value.to_str()) {
        None => (Some(PathBuf::from(collector::DEFAULT_INDEX)), 1),
        Some("--object-index") => (
            Some(PathBuf::from(
                arguments.get(2).ok_or("--object-index requires a path")?,
            )),
            3,
        ),
        Some("--no-object-index") => (None, 2),
        Some(other) => return Err(format!("unknown report option {other}")),
    };
    if arguments.len() != expected {
        return Err("report received extra arguments".into());
    }
    report::regenerate(&capture, index.as_deref())
}

fn probe() -> Result<(), String> {
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online")
        .map_err(|e| format!("read online CPU mask: {e}"))?;
    let cpu = cpuset::parse(&online)?
        .into_iter()
        .next()
        .ok_or("online CPU mask is empty")?;
    match sys::CpuEvents::open(cpu, collector::DEFAULT_RATE_HZ, 1) {
        Ok(events) => {
            println!(
                "td-profiler-supported cpu={} metadata-id={} sample-id={}",
                events.cpu(),
                events.metadata_id,
                events.sample_id
            );
            Ok(())
        }
        Err(error) if matches!(error.raw_os_error(), Some(1 | 13)) => Err(format!(
            "unsupported-permission: perf_event_open was denied ({error})"
        )),
        Err(error) => Err(format!("unsupported-perf-abi: {error}")),
    }
}

fn take<'a>(arguments: &'a [OsString], at: &mut usize, option: &str) -> Result<&'a OsStr, String> {
    let value = arguments
        .get(*at)
        .ok_or_else(|| format!("{option} requires a value"))?;
    *at = at.saturating_add(1);
    Ok(value)
}

fn text(value: &OsStr, option: &str) -> Result<String, String> {
    value
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{option} value is not UTF-8"))
}

fn number<T: std::str::FromStr>(value: &OsStr, option: &str) -> Result<T, String> {
    value
        .to_str()
        .ok_or_else(|| format!("{option} value is not UTF-8"))?
        .parse()
        .map_err(|_| format!("{option} value is not a valid number"))
}

fn current_credentials() -> Result<(u32, u32), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("read current credentials: {e}"))?;
    let uid = credential(&status, "Uid:")?;
    let gid = credential(&status, "Gid:")?;
    Ok((uid, gid))
}

fn credential(status: &str, label: &str) -> Result<u32, String> {
    status
        .lines()
        .find_map(|line| {
            line.strip_prefix(label)
                .and_then(|rest| rest.split_ascii_whitespace().next())
                .and_then(|value| value.parse().ok())
        })
        .ok_or_else(|| format!("/proc/self/status has no valid {label} line"))
}

fn usage() -> String {
    "usage: td-profiler collect [--root PATH] [--object-index PATH|--no-object-index] \
     [--deployment ID] [--profiler-build PATH] [--uid N --gid N] [--rate-hz N] \
     [--duration-secs N|--duration-ms N] [--once]\n       td-profiler report ABSOLUTE-CAPTURE \
     [--object-index PATH|--no-object-index]  # maintenance writer; writes \
     ABSOLUTE-CAPTURE/regenerated\n       td-profiler index ROOT OUTPUT \
     [--exclude-registry REGISTRY APPLICATION_ROOTS] [--exclude-store-item STORE_ITEM]...\n       \
     td-profiler evidence CAPTURE-ROOT \
     [--timeout-secs N] [--attribution-timeout-secs N] --uid N --gid N \
     [--attribution-cmdline-token TOKEN]\n       td-profiler probe"
        .into()
}

#[cfg(test)]
mod confinement {
    #![allow(clippy::unwrap_used)]

    const MAIN: &str = include_str!("main.rs");
    const COLLECTOR: &str = include_str!("collector.rs");
    const SYS: &str = include_str!("sys.rs");

    #[test]
    fn unsafe_is_confined_to_the_one_raw_linux_module() {
        let shipped = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert!(shipped.contains("#![deny(unsafe_code)]"));
        assert_eq!(shipped.matches("#[allow(unsafe_code)]").count(), 1);
        assert_eq!(shipped.matches("mod sys;").count(), 1);
        assert!(!COLLECTOR.contains("unsafe"));
        assert_eq!(SYS.matches("core::arch::asm!").count(), 1);
        assert_eq!(SYS.matches("\"syscall\"").count(), 1);
    }

    #[test]
    fn syscall_and_ioctl_rosters_are_exact() {
        for pin in [
            "const SYS_CLOSE: usize = 3;",
            "const SYS_POLL: usize = 7;",
            "const SYS_MMAP: usize = 9;",
            "const SYS_MUNMAP: usize = 11;",
            "const SYS_IOCTL: usize = 16;",
            "const SYS_SOCKET: usize = 41;",
            "const SYS_RECVFROM: usize = 45;",
            "const SYS_BIND: usize = 49;",
            "const SYS_SETUID: usize = 105;",
            "const SYS_SETGID: usize = 106;",
            "const SYS_SETGROUPS: usize = 116;",
            "const SYS_CLOCK_GETTIME: usize = 228;",
            "const SYS_PERF_EVENT_OPEN: usize = 298;",
        ] {
            assert!(SYS.contains(pin), "missing syscall pin {pin}");
        }
        assert_eq!(SYS.matches("const SYS_").count(), 13);
        assert_eq!(SYS.matches("SYS_POLL,").count(), 1);
        let production = SYS.split_once("#[cfg(test)]").unwrap().0;
        let compact: String = production.split_whitespace().collect();
        assert!(!compact.contains("pubfnpoll_readable"));
        for pin in [
            "fnpoll_readable(fds:&mut[PollFd],millis:u8)",
            "pubfnwait(&self,cpus:&[CpuEvents],millis:u8)",
            "events:POLLIN,",
            "syscall6(SYS_POLL,fds.as_mut_ptr()asusize,fds.len(),millis.into(),0,0,0",
            "PollFd::read(-1);crate::report::MAX_PROFILE_CPUS+1",
            "std::iter::once(self.fd).chain(cpus.iter().map(|cpu|cpu.metadata_fd))",
            "p.revents&!POLLIN!=0",
        ] {
            assert!(compact.contains(pin), "missing poll pin {pin}");
        }
        for request in [
            "const PERF_EVENT_IOC_ENABLE: usize = 0x2400;",
            "const PERF_EVENT_IOC_DISABLE: usize = 0x2401;",
            "const PERF_EVENT_IOC_SET_OUTPUT: usize = 0x2405;",
            "const PERF_EVENT_IOC_ID: usize = 0x8008_2407;",
        ] {
            assert!(SYS.contains(request), "missing ioctl pin {request}");
        }
        assert_eq!(SYS.matches("const PERF_EVENT_IOC_").count(), 4);
    }

    #[test]
    fn collector_has_only_a_kernel_notification_socket_and_no_export_surface() {
        let shipped = MAIN.split_once("#[cfg(test)]").unwrap().0;
        let topology = include_str!("topology.rs")
            .split_once("#[cfg(test)]")
            .unwrap()
            .0;
        assert!(!topology.contains("unsafe"));
        assert_eq!(topology.matches("sys::UeventSocket::open()").count(), 1);
        assert_eq!(SYS.matches("SYS_SOCKET,").count(), 1);
        assert_eq!(SYS.matches("SYS_BIND,").count(), 1);
        assert_eq!(SYS.matches("SYS_RECVFROM,").count(), 1);
        for forbidden in ["TcpStream", "UnixStream", "listen(", "sendmsg", "recvmsg"] {
            assert!(!shipped.contains(forbidden));
            assert!(!COLLECTOR.contains(forbidden));
            assert!(!SYS.contains(forbidden));
            assert!(!topology.contains(forbidden));
        }
    }
}

#[cfg(test)]
mod arguments {
    #![allow(clippy::unwrap_used)]

    use super::index_exclusions;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn laptop_sampling_can_still_be_overridden() {
        for (t14s, rate) in [(true, 19), (false, 99)] {
            assert_eq!(super::collect_options(&[], t14s).unwrap().rate_hz, rate);
            let explicit = args(&["--rate-hz", "37"]);
            assert_eq!(super::collect_options(&explicit, t14s).unwrap().rate_hz, 37);
        }
    }

    #[test]
    fn store_items_repeat_and_the_registry_is_given_once() {
        let (registry, items) = index_exclusions(&args(&[
            "--exclude-store-item",
            "/td/store/a-rust",
            "--exclude-registry",
            "/r/apps.tsv",
            "/r/roots.tsv",
            "--exclude-store-item",
            "/td/store/b-other",
        ]))
        .unwrap();
        assert_eq!(
            registry,
            Some((PathBuf::from("/r/apps.tsv"), PathBuf::from("/r/roots.tsv")))
        );
        assert_eq!(
            items,
            [
                PathBuf::from("/td/store/a-rust"),
                PathBuf::from("/td/store/b-other")
            ]
        );
        assert_eq!(index_exclusions(&[]).unwrap(), (None, Vec::new()));
        for refused in [
            &[
                "--exclude-registry",
                "/a",
                "/b",
                "--exclude-registry",
                "/c",
                "/d",
            ][..],
            &["--exclude-store-item"],
            &["--exclude-registry", "/a"],
            &["--exclude-other", "/a"],
        ] {
            assert!(index_exclusions(&args(refused)).is_err(), "{refused:?}");
        }
    }
}
