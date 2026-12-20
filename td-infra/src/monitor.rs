//! Sample the forge with the two identities it already admits.
use crate::{admin, Result};
use std::io::Write;
use std::time::Duration;

const INVALID: &str =
    "expected distinct operator and observer aliases, minimum free MiB and minimum online slots";
const OUTPUT: &str = "monitor output failed";
const UNITS: &[&str] = &[
    "sshd",
    "td-admin",
    "forge-db",
    "forge-prepare",
    "forge-primary",
    "forge-backup",
    "receive-primary",
    "receive-backup",
    "review-scgi",
    "review-https",
];

struct Monitor<'a> {
    operator: &'a str,
    observer: &'a str,
    free: u64,
    online: u64,
}

fn decimal(word: &str) -> Option<u64> {
    if !word.bytes().all(|b| b.is_ascii_digit()) || (word.len() > 1 && word.starts_with('0')) {
        return None;
    }
    word.parse().ok()
}

fn hash(value: &str, git: bool) -> bool {
    (value.len() == 64 || (git && value.len() == 40))
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

struct Mirror<'a> {
    state: &'a str,
    confirmed: u64,
    expected: &'a str,
}

fn mirrors(text: &str) -> Option<(Mirror<'_>, Mirror<'_>)> {
    let mut rows = text.strip_suffix('\n')?.split('\n');
    let mut read = |name| {
        let mut words = rows.next()?.split(' ');
        if words.next()? != name {
            return None;
        }
        let state = words.next()?;
        let confirmed = decimal(words.next()?)?;
        let expected = words.next()?;
        let next = decimal(words.next()?)?;
        let ticket = words.next()?;
        let result = words.next()?;
        let attempt = decimal(words.next()?)?;
        let binding = words.next()?;
        if !(hash(expected, true) || (expected == "-" && confirmed == 0))
            || (confirmed > 0 && attempt == 0)
            || !hash(binding, false)
        {
            return None;
        }
        if next == 0 {
            if !matches!(state, "current" | "restore")
                || confirmed == 0
                || ticket != "-"
                || result != "-"
            {
                return None;
            }
        } else if !matches!(
            state,
            "pending" | "sending" | "retry" | "diverged" | "refused" | "restore"
        ) || next <= confirmed
            || !hash(ticket, false)
            || !hash(result, true)
        {
            return None;
        }
        if state == "restore" && !hash(words.next()?, false) {
            return None;
        }
        if words.next().is_some() {
            return None;
        }
        Some(Mirror {
            state,
            confirmed,
            expected,
        })
    };
    let backup = read("backup")?;
    let primary = read("primary")?;
    rows.next().is_none().then_some((primary, backup))
}

#[derive(Default)]
struct Slots {
    configured: u64,
    online: u64,
    idle: u64,
    busy: u64,
}

fn identity(name: &str, punctuation: &[u8]) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || punctuation.contains(&c))
}

fn slots(policy: &str, activity: &str) -> Option<Slots> {
    let mut counts = Slots::default();
    if policy.is_empty() && activity.is_empty() {
        return Some(counts);
    }
    let mut live = activity.strip_suffix('\n')?.split('\n');
    let mut last = "";
    for (index, row) in policy.strip_suffix('\n')?.split('\n').enumerate() {
        let mut fields = row.split(' ');
        let name = fields.next()?;
        if index >= 64 || name <= last || !identity(name, b"-._") {
            return None;
        }
        last = name;
        let version = decimal(fields.next()?)?;
        let priority = decimal(fields.next()?)?;
        let cap = decimal(fields.next()?)?;
        let actor = fields.next()?;
        if version == 0
            || priority > 65535
            || cap > 16
            || !identity(actor, b"-._@")
            || fields.next().is_some()
        {
            return None;
        }
        let mut fields = live.next()?.split(' ');
        if fields.next()? != name {
            return None;
        }
        let idle = decimal(fields.next()?)?;
        let busy = decimal(fields.next()?)?;
        let total = idle.checked_add(busy)?;
        if total > 16 || fields.next().is_some() {
            return None;
        }
        // Idle sessions can exceed a limit. Draining leaves busy jobs alive.
        counts.configured += cap;
        counts.online += total.min(cap);
        counts.idle += idle.min(cap.saturating_sub(busy));
        counts.busy += busy;
    }
    live.next().is_none().then_some(counts)
}

fn disk(text: &str) -> Option<u64> {
    let (header, count) = text.strip_suffix('\n')?.split_once('\n')?;
    if !matches!(header.trim(), "Avail" | "Available") || count.contains('\n') {
        return None;
    }
    Some(decimal(count.trim())? / 1024)
}

fn service_status<'a>(text: &'a str, unit: &str) -> Option<&'a str> {
    let mut rows = text
        .strip_suffix('\n')?
        .split('\n')
        .filter_map(|row| row.strip_prefix(unit)?.strip_prefix(' '));
    let mut fields = rows.next()?.split(' ');
    let state = fields.next()?;
    let pid = fields.next()?.strip_prefix("pid=")?;
    if pid != "-" && decimal(pid)? == 0 {
        return None;
    }
    let failures = decimal(fields.next()?.strip_prefix("failures=")?)?;
    if rows.next().is_some() {
        return None;
    }
    match fields.next() {
        Some("leaf=unproven") if state == "stopping" && fields.next().is_none() => {}
        None => {}
        _ => return None,
    }
    match state {
        "ready" if pid == "-" => Some("no-pid"),
        "ready" if failures != 0 => Some("ready-with-failures"),
        "ready" | "down" | "starting" | "stopped" | "stopping" | "failed" | "held" | "skipped" => {
            Some(state)
        }
        _ => None,
    }
}

fn read<'a>(
    host: &str,
    user: Option<&'static str>,
    words: &[&str],
    buf: &'a mut [u8],
) -> Option<&'a str> {
    let n = admin::exchange(admin::ssh(host, user, words), Duration::from_secs(25), buf).ok()?;
    let reply = std::str::from_utf8(buf.get(..n)?).ok()?;
    (!reply.chars().any(|c| c.is_control() && c != '\n')).then_some(reply)
}

fn sample(
    config: &Monitor<'_>,
    out: &mut impl Write,
    mut read: impl for<'a> FnMut(&str, Option<&'static str>, &[&str], &'a mut [u8]) -> Option<&'a str>,
) -> Result<()> {
    let mut status = [0; 16385];
    let mut free = [0; 257];
    let mut destinations = [0; 2049];
    let mut before = [0; 16385];
    let mut after = [0; 16385];
    let mut activity = [0; 8193];
    let services = read(
        config.observer,
        None,
        &["/bin/td-svc", "status"],
        &mut status,
    );
    let space = read(
        config.observer,
        None,
        &["/bin/df", "-k", "--output=avail", "/var"],
        &mut free,
    )
    .and_then(disk);
    let mirrors = read(
        config.operator,
        Some("td-git"),
        &["mirrors"],
        &mut destinations,
    )
    .and_then(mirrors);
    let builders = (|| {
        let policy = read(config.operator, Some("td-git"), &["builders"], &mut before)?;
        let live = read(
            config.operator,
            Some("td-git"),
            &["builder-status"],
            &mut activity,
        )?;
        // A policy edit between snapshots invalidates the capacity estimate.
        let check = read(config.operator, Some("td-git"), &["builders"], &mut after)?;
        if check != policy {
            return None;
        }
        slots(policy, live)
    })();
    report(config, services, space, mirrors, builders, out)
}

fn report(
    config: &Monitor<'_>,
    services: Option<&str>,
    space: Option<u64>,
    mirrors: Option<(Mirror<'_>, Mirror<'_>)>,
    builders: Option<Slots>,
    out: &mut impl Write,
) -> Result<()> {
    let mut healthy = true;
    write!(out,r#"{{"type":"monitor","observer":"{}","operator":"{}","min_free_mib":{},"min_online_slots":{},"services":{{"#,config.observer,config.operator,config.free,config.online).map_err(|_|OUTPUT)?;
    for (i, unit) in UNITS.iter().enumerate() {
        let state = services
            .and_then(|s| service_status(s, unit))
            .unwrap_or("unknown");
        healthy &= state == "ready";
        let sep = if i == 0 { "" } else { "," };
        write!(out, r#"{sep}"{unit}":"{state}""#).map_err(|_| OUTPUT)?;
    }
    out.write_all(br#"},"free_mib":"#).map_err(|_| OUTPUT)?;
    if let Some(free) = space {
        healthy &= free >= config.free;
        write!(out, "{free}").map_err(|_| OUTPUT)?;
    } else {
        healthy = false;
        out.write_all(b"null").map_err(|_| OUTPUT)?;
    }
    out.write_all(br#","mirrors":"#).map_err(|_| OUTPUT)?;
    if let Some((primary, backup)) = mirrors {
        let synced = primary.state == "current"
            && backup.state == "current"
            && primary.confirmed == backup.confirmed
            && primary.expected == backup.expected;
        healthy &= synced;
        write!(out,r#"{{"primary":"{}","backup":"{}","primary_ack":{},"backup_ack":{},"synced":{synced}}}"#,primary.state,backup.state,primary.confirmed,backup.confirmed).map_err(|_|OUTPUT)?;
    } else {
        healthy = false;
        out.write_all(b"null").map_err(|_| OUTPUT)?;
    }
    out.write_all(br#","builders":"#).map_err(|_| OUTPUT)?;
    if let Some(b) = builders {
        healthy &= b.online >= config.online;
        write!(
            out,
            r#"{{"configured":{},"online":{},"idle":{},"busy":{}}}"#,
            b.configured, b.online, b.idle, b.busy
        )
        .map_err(|_| OUTPUT)?;
    } else {
        healthy = false;
        out.write_all(b"null").map_err(|_| OUTPUT)?;
    }
    writeln!(out, r#","healthy":{healthy}}}"#).map_err(|_| OUTPUT)?;
    out.flush().map_err(|_| OUTPUT)?;
    if healthy {
        Ok(())
    } else {
        Err("forge check failed or incomplete")
    }
}

pub(super) fn run(args: &[&str], out: &mut impl Write) -> Result<()> {
    let apply = args.strip_prefix(&["--apply"]);
    let [operator, observer, free, online] = apply.unwrap_or(args) else {
        return Err(INVALID);
    };
    if !admin::valid_host(operator)
        || !admin::valid_host(observer)
        || operator.eq_ignore_ascii_case(observer)
    {
        return Err(INVALID);
    }
    let free = decimal(free).ok_or(INVALID)?;
    let online = decimal(online).filter(|n| *n <= 1024).ok_or(INVALID)?;
    if apply.is_none() {
        return writeln!(out,r#"{{"mode":"plan","command":"monitor","operator":"{operator}","observer":"{observer}","min_free_mib":{free},"min_online_slots":{online}}}"#).map_err(|_|OUTPUT);
    }
    sample(
        &Monitor {
            operator,
            observer,
            free,
            online,
        },
        out,
        read,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    use td_json::{json, parse, Json};

    const POLICY: &str = "desktop 4 250 2 operator\nlaptop 2 10 0 operator\n";
    const ACTIVITY: &str = "desktop 5 1\nlaptop 1 2\n";

    fn fixture(replace: &str, value: &str) -> (bool, Json) {
        let config = Monitor {
            operator: "forge-git",
            observer: "forge-observer",
            free: 8,
            online: 2,
        };
        let services = UNITS
            .iter()
            .map(|unit| format!("{unit} ready pid=42 failures=0\n"))
            .collect::<String>();
        let hash = "a".repeat(64);
        let mirrors = format!(
            "backup current 3 {hash} 0 - - 4 {hash}\nprimary current 3 {hash} 0 - - 4 {hash}\n"
        );
        let mut out = Vec::new();
        let mut words = Vec::new();
        let ok = sample(&config, &mut out, |host, user, cmd, buf| {
            let command = cmd.join(" ");
            let src = match command.as_str() {
                "/bin/td-svc status" => services.as_str(),
                "/bin/df -k --output=avail /var" => "  Avail\n 8192\n",
                "mirrors" => &mirrors,
                "builders" => POLICY,
                "builder-status" => ACTIVITY,
                _ => panic!("unexpected command"),
            };
            let observer = command.starts_with("/bin/");
            assert_eq!(
                host,
                if observer {
                    "forge-observer"
                } else {
                    "forge-git"
                }
            );
            assert_eq!(user, if observer { None } else { Some("td-git") });
            words.push(command.clone());
            let response = if command == replace || (replace == "edited" && words.len() == 6) {
                value
            } else {
                src
            };
            buf[..response.len()].copy_from_slice(response.as_bytes());
            std::str::from_utf8(&buf[..response.len()]).ok()
        })
        .is_ok();
        assert_eq!(
            words,
            [
                "/bin/td-svc status",
                "/bin/df -k --output=avail /var",
                "mirrors",
                "builders",
                "builder-status",
                "builders"
            ]
        );
        let row = parse(std::str::from_utf8(&out).unwrap()).unwrap();
        assert_eq!(row["healthy"], json!(ok));
        (ok, row)
    }

    #[test]
    fn monitors_current_and_draining_slots() {
        let (ok, row) = fixture("", "");
        assert!(ok);
        assert_eq!(row["free_mib"], json!(8));
        assert_eq!(
            row["builders"],
            json!({"configured":2,"online":2,"idle":1,"busy":3})
        );
        assert!(fixture("builder-status", "desktop 0 2\nlaptop 0 0\n").0);
        assert!(!fixture("builder-status", "desktop 1 0\nlaptop 16 0\n").0);
        assert!(!fixture("/bin/df -k --output=avail /var", "Available\n8191\n").0);
        assert_eq!(
            fixture("edited", "desktop 5 250 0 operator\n").1["builders"],
            json!(null)
        );
        assert_eq!(
            fixture("/bin/td-svc status", "sshd down pid=- failures=0\n").1["services"]["forge-db"],
            json!("unknown")
        );
    }

    #[test]
    fn historical_failures_do_not_imply_a_restart_in_progress() {
        let units = UNITS
            .iter()
            .map(|s| format!("{s} ready pid=7 failures=1\n"))
            .collect::<String>();
        let (ok, row) = fixture("/bin/td-svc status", &units);
        assert!(!ok);
        assert_eq!(row["services"]["sshd"], json!("ready-with-failures"));
    }

    #[test]
    fn policy_actor_matches_the_operator_or_review_identity() {
        let policy = |actor: &str| format!("pc 1 1 1 {actor}\n");
        for invalid in ["", "-actor", "@actor", "a+b", "actor/ops", &"a".repeat(65)] {
            assert!(slots(&policy(invalid), "pc 1 0\n").is_none());
        }
        for valid in ["operator", "A.b_c-1@example.org", &"a".repeat(64)] {
            assert!(slots(&policy(valid), "pc 1 0\n").is_some());
        }
    }

    #[test]
    fn corrupted_or_inconsistent_probes_fail_closed() {
        assert_eq!(slots("", "").unwrap().online, 0);
        for bad in [
            "",
            "desktop 1 0\n",
            "desktop 1 0\nlaptop 1 0",
            "desktop 17 0\nlaptop 1 0\n",
            "desktop 1 0\ndesktop 1 0\n",
        ] {
            assert!(slots(POLICY, bad).is_none());
        }
        for bad in [
            "junk\n0\n",
            "Avail\n1000\n200\n",
            "Avail\n18446744073709551616\n",
            "Avail\n-1\n",
        ] {
            assert!(disk(bad).is_none())
        }
        for bad in [
            "sshd ready pid=- failures=0\n",
            "sshd ready pid=12 failures=1\n",
            "sshd ready pid=12 failures=0\nsshd failed pid=- failures=1\n",
            "sshd ready pid=12 failures=0",
        ] {
            assert_ne!(service_status(bad, "sshd"), Some("ready"));
        }
        assert_eq!(
            service_status("sshd stopping pid=- failures=3 leaf=unproven\n", "sshd"),
            Some("stopping")
        );
    }

    #[test]
    fn mismatched_landing_and_restore_require_attention() {
        let hash = "b".repeat(64);
        let token = "a".repeat(64);
        for (state, entry) in [
            (
                "restore",
                format!("restore 3 {hash} 0 - - 4 {hash} {token}"),
            ),
            ("current", format!("current 2 {hash} 0 - - 4 {hash}")),
            ("current", format!("current 3 {token} 0 - - 4 {hash}")),
            (
                "diverged",
                format!("diverged 3 {hash} 4 {hash} {hash} 5 {hash}"),
            ),
            (
                "refused",
                format!("refused 3 {hash} 4 {hash} {hash} 5 {hash}"),
            ),
            ("pending", format!("pending 0 - 1 {hash} {hash} 0 {hash}")),
        ] {
            let (ok, row) = fixture(
                "mirrors",
                &format!("backup {entry}\nprimary current 3 {hash} 0 - - 4 {hash}\n"),
            );
            assert!(!ok);
            assert_eq!(row["mirrors"]["backup"], json!(state));
            assert!(!row.to_string().contains(&token));
        }
        assert_eq!(
            fixture("mirrors", "backup current\n").1["mirrors"],
            json!(null)
        );
    }

    #[test]
    fn read_only_plan_and_role_separation() {
        let mut out = Vec::new();
        run(&["forge-operator", "forge-observer", "0", "1"], &mut out).unwrap();
        assert_eq!(
            parse(std::str::from_utf8(&out).unwrap()).unwrap()["mode"],
            json!("plan")
        );
        for args in [
            ["-v", "normal", "0", "0"],
            ["same", "SAME", "0", "0"],
            ["a", "b", "1", "1025"],
            ["a", "b", "0", "-1"],
        ] {
            assert!(run(&args, &mut out).is_err())
        }
        let cmd = admin::ssh("operator", Some("td-git"), &["mirrors"]);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"-oStrictHostKeyChecking=yes"));
        assert!(args.ends_with(&["-l", "td-git", "--", "operator", "mirrors"]));
    }
}
