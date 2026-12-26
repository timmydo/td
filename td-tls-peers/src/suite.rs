//! BoringSSL's test suite, with this program as the shim it drives.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

/// The tests switched off, each with why, and what the suite's names for errors
/// are called here.
const CONFIG: &str = include_str!("../suite.json");

/// Tests of this suite's that pass, those that ask for a feature td-tls does
/// not have, and those switched off. A test that stops running would not fail,
/// nor a new one that a pattern of suite.json happens to fit, so all are held to
/// the number they should be.
const PASSED: usize = 616;
const UNIMPLEMENTED: usize = 5434;
const DISABLED: usize = 2067;

/// The tests switched off for "Another alert", and td's: what the runner, a Go
/// program, calls it, or nothing where td is to end the stream without one, as
/// it was sent one itself. They run with the others switched off, each to fail
/// by exactly that: the runner cannot be told of another alert than BoringSSL's.
const ALERTS: &[(&str, &str)] = &[
    ("DuplicateExtensionClient-TLS-TLS12", "illegal parameter"),
    // It is refused for being there, before it comes again.
    (
        "DuplicateExtensionClient-TLS-TLS13",
        "unsupported extension",
    ),
    ("DuplicateExtensionServer-TLS-TLS12", "illegal parameter"),
    ("DuplicateExtensionServer-TLS-TLS13", "illegal parameter"),
    ("EncryptedExtensionsWithKeyShare-TLS13", "illegal parameter"),
    ("GarbageCertificate-Client-TLS12", "bad certificate"),
    ("GarbageCertificate-Client-TLS13", "bad certificate"),
    ("GarbageCertificate-Server-TLS13", "bad certificate"),
    ("Renegotiate-Server-Forbidden", "unexpected message"),
    ("SendWarningAlerts-TLS13", ""),
    (
        "SkipEarlyData-SecondClientHelloEarlyData-TLS13",
        "illegal parameter",
    ),
    ("TLS13-HRR-InvalidCompressionMethod", "illegal parameter"),
    (
        "TrailingMessageData-ClientFinished-TLS",
        "error decoding message",
    ),
    (
        "TrailingMessageData-ServerFinished-TLS",
        "error decoding message",
    ),
    (
        "TrailingMessageData-TLS13-ClientFinished-TLS",
        "error decoding message",
    ),
    (
        "TrailingMessageData-TLS13-ServerFinished-TLS",
        "error decoding message",
    ),
    ("UnencryptedEncryptedExtensions", "unexpected message"),
];

/// The one of those switched off that is not run with the others: td says no and
/// goes on, and the runner waits for an end until `IDLE`.
const ENDLESS: &str = "Renegotiate-Client-Forbidden-1";

/// When the runner takes a read or write to hang.
const IDLE: &str = "5m";

pub const MARKER: &str = "TD-TLS-SUITE-OK";

pub fn run(runner: &Path, dir: &Path) -> Result<(), String> {
    let config = dir.join("suite.json");
    std::fs::write(&config, CONFIG).map_err(|e| format!("write {}: {e}", config.display()))?;
    let shim = std::env::current_exe().map_err(|e| format!("find this program: {e}"))?;
    let start = |more: &[&str]| -> Result<Output, String> {
        Command::new(runner)
            .arg("-shim-path")
            .arg(&shim)
            .arg("-shim-extra-flags=-shim")
            .arg("-shim-config")
            .arg(&config)
            .args(["-allow-unimplemented", "-pipe", "-num-workers", "4"])
            // Its 15 seconds are not enough on a machine with much other work.
            .args(["-idle-timeout", IDLE])
            .args(more)
            .current_dir(dir)
            .env("TMPDIR", dir)
            .output()
            .map_err(|e| format!("start {}: {e}", runner.display()))
    };
    let output = start(&[])?;
    let report = String::from_utf8_lossy(&output.stdout);
    let count = |word: &str| report.lines().filter(|l| l.starts_with(word)).count();
    let counts = (count("PASSED ("), count("UNIMPLEMENTED ("));
    if !output.status.success() || counts != (PASSED, UNIMPLEMENTED) {
        for line in report.lines() {
            if !line.starts_with("PASSED (") && !line.starts_with("UNIMPLEMENTED (") {
                println!("{line}");
            }
        }
        return Err(format!(
            "{}; (passed, not in td-tls) = {counts:?}, not {:?}: {}",
            output.status,
            (PASSED, UNIMPLEMENTED),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let mut again = patterns();
    again.retain(|pattern| *pattern != ENDLESS);
    let output = start(&["-include-disabled", "-test", &again.join(";")])?;
    let report = String::from_utf8_lossy(&output.stdout);
    other_alerts(&report, ALERTS)?;
    let ran = ["PASSED (", "UNIMPLEMENTED (", "FAILED ("];
    let off = report
        .lines()
        .filter(|l| ran.iter().any(|r| l.starts_with(r)));
    match off.count() + [ENDLESS].len() {
        DISABLED => {}
        off => return Err(format!("{off} tests are switched off, not {DISABLED}")),
    }
    println!("{MARKER} {PASSED}");
    Ok(())
}

/// Those of suite.json by which tests are switched off.
fn patterns() -> Vec<&'static str> {
    let disabled = CONFIG.lines().take_while(|line| !line.contains("ErrorMap"));
    disabled
        .filter_map(|line| line.trim().strip_prefix('"')?.split_once("\": \""))
        .map(|(pattern, _)| pattern)
        .collect()
}

/// Whether each of `expected` failed, and for its alert alone. An end of
/// another kind, a time that ran out or an error of the runner's, is not "none",
/// nor is one that td has another reason for than an alert it was sent.
fn other_alerts(report: &str, expected: &[(&str, &str)]) -> Result<(), String> {
    let mut ends = BTreeMap::new();
    let (mut failed, mut got, mut told) = (None, false, false);
    for line in report.lines() {
        if let Some(name) = line.strip_prefix("FAILED (") {
            (failed, got, told) = (name.strip_suffix(')'), false, false);
        } else if line == "got:" {
            got = true;
        } else if line.starts_with("\t\t:Alert(") {
            told = true;
        } else if line == "want:" {
            // What follows is of the suite, not of td.
            failed = None;
        } else if let (true, Some(local)) = (got, line.strip_prefix("\tlocal: \"")) {
            if let Some(name) = failed.take() {
                ends.insert(name, (local.strip_suffix('"').unwrap_or(local), told));
            }
        }
    }
    let wrong: Vec<_> = expected
        .iter()
        .filter_map(|(name, alert)| {
            let meant = match *alert {
                "" => "EOF".to_string(),
                alert => format!("remote error: {alert}"),
            };
            let end = ends.get(name).copied();
            let is_meant =
                end.is_some_and(|(end, told)| end == meant && (told || !alert.is_empty()));
            (!is_meant).then(|| format!("{name}: {end:?}, not {meant:?}"))
        })
        .collect();
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!("another alert:\n{}", wrong.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_fails_by_the_alert_it_should() {
        let block = |name: &str, local: &str| {
            let why = if local == "EOF" {
                "Alert(90)"
            } else {
                "Illegal"
            };
            format!(
                "FAILED ({name})\nunexpected error\ngot:\n\tstderr:\n\t\t:{why}:\n\n\
                 \tlocal: \"{local}\"\n\tchild: \"exit status 1\"\n\nwant:\n\
                 \tlocal: \"remote error: error decoding message\"\n"
            )
        };
        let report = block("A", "remote error: illegal parameter") + &block("B", "EOF");
        let judge = |expected: &[(&str, &str)]| other_alerts(&report, expected).is_ok();
        assert!(judge(&[("A", "illegal parameter"), ("B", "")]));
        assert!(!judge(&[("A", "error decoding message")]));
        assert!(!judge(&[("A", "")]));
        assert!(!judge(&[("B", "illegal parameter")]));
        // Ended, but not for an alert.
        let closed = report.replace(":Alert(90):", ":Closed:");
        assert!(other_alerts(&closed, &[("B", "")]).is_err());
        // One that passes, or does not run.
        assert!(!judge(&[("C", "")]));
        // One that hangs, or ends by an error of the runner's own.
        for other in ["read tcp 127.0.0.1:1: i/o timeout", "local error: bad", ""] {
            assert!(other_alerts(&block("D", other), &[("D", "")]).is_err());
        }
        // Nothing got: what was wanted is not it.
        let silent = "FAILED (E)\nunexpected error\ngot:\n\tchild: \"exit status 1\"\n\n\
                      want:\n\tlocal: \"remote error: illegal parameter\"\n";
        assert!(other_alerts(silent, &[("E", "illegal parameter")]).is_err());
    }

    /// Those with an alert here are those switched off for it.
    #[test]
    fn every_other_alert_has_its_tests() {
        let patterns: Vec<_> = CONFIG
            .lines()
            .filter(|line| line.contains("\": \"Another alert"))
            .filter_map(|line| line.trim().strip_prefix('"')?.split_once('"'))
            .map(|(pattern, _)| pattern)
            .collect();
        assert_eq!(patterns.len(), 9);
        fn covers(pattern: &str, name: &str) -> bool {
            match pattern.split_once('*') {
                None => pattern == name,
                Some((start, more)) => name.strip_prefix(start).is_some_and(|rest| {
                    let mut ends = rest.char_indices().map(|(at, _)| at).chain([rest.len()]);
                    ends.any(|at| rest.get(at..).is_some_and(|rest| covers(more, rest)))
                }),
            }
        }
        assert_eq!(CONFIG.matches(&format!("\"{ENDLESS}\": ")).count(), 1);
        assert!(covers("A-*-C*", "A-b-C-d") && covers("A", "A"));
        assert!(!covers("A-*-C", "A-b-C-d") && !covers("A", "A-b"));
        for pattern in &patterns {
            assert!(ALERTS.iter().any(|(name, _)| covers(pattern, name)));
        }
        for (name, _) in ALERTS {
            assert!(patterns.iter().any(|pattern| covers(pattern, name)));
        }
    }
}
