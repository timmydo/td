//! The command lines that td-forge takes, and what it says to a wrong one.
use std::io::{self, Write};

/// Each form after the program's name. Commands that take the same words
/// share one.
const FORMS: &[&str] = &[
    "upload-pack FILE|DIR",
    "serve-backup DB RUN REPO",
    "verify-bundle FILE",
    "import-bundle FILE DIR",
    "cat-object DIR ID",
    "cat-path REPO REF EXPECTED PATH",
    "cat-paths REPO REF EXPECTED PATH...",
    "cat-blobs REPO REF EXPECTED ID...",
    "diff-paths REPO REF EXPECTED BASE",
    "diff-commit REPO REF EXPECTED COMMIT",
    "diff-series REPO REF EXPECTED BASE",
    "landing-trees|landing-diff|landing-diff-series REPO BRANCH REV:TIP TARGET AGAINST THROUGH",
    "landing-series REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER",
    "landing-bundle REPO BRANCH REV:TIP TARGET AGAINST THROUGH COMMITTER CANDIDATE",
    "review-base REPO BRANCH EXPECTED TARGET AGAINST",
    "review-overlap REPO BRANCH EXPECTED TARGET AGAINST",
    "series REPO REF EXPECTED BASE",
    "init REPO sha1|sha256",
    "update-refs REPO REF OLD BUNDLE [REF OLD BUNDLE ...]",
    "fork-ref REPO SOURCE EXPECTED BRANCH",
    "fsck REPO REF EXPECTED",
    "show-ref REPO",
    "ref-log REPO",
    "issues REPO [AREA]",
    "issues-closed REPO",
    "issue REPO NUMBER",
    "issue-new REPO AREA",
    "issue-edit REPO NUMBER VERSION AREA",
    "issue-priority REPO NUMBER VERSION now|next|later|unsorted",
    "issue-close REPO NUMBER VERSION",
    "issue-reopen REPO NUMBER VERSION",
    "issue-claim REPO NUMBER BRANCH",
    "issue-release REPO NUMBER [BRANCH]",
    "issue-areas REPO",
    "issue-area REPO add|remove NAME",
    "close-landed REPO",
    "inbox REPO",
    "prepare-queue REPO IDENTITY",
    "prepare-live REPO IDENTITY SUITE SECONDS",
    "claim-check REPO SUITE",
    "check-report REPO JOB",
    "serve-ready REPO NAME IDENTITY SUITE [TICKET JOB running|fail|canceled]",
    "worker setup|setup-new SLOTS SUITE CHECKOUT MAIN_URL DEST [--kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...]",
    "worker refresh TOKEN SUITE CHECKOUT MAIN_URL DEST",
    "worker enable",
    "worker enable SLOTS SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...]",
    "worker serve [--machine NAME]",
    "worker status|summary|diagnostics|settings|disable",
    "worker acknowledge SLOT JOB [TOKEN]",
    "work-ready SUITE one|live|daemon BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]] --connect TRANSPORT [ARG ...]",
    "serve-builder REPO NAME IDENTITY SUITE",
    "builder-status REPO",
    "job-builder REPO JOB",
    "builders REPO",
    "machines REPO",
    "machine report [--machine NAME] [DIR]",
    "builder-log REPO NAME [AFTER]",
    "set-builder REPO NAME PREVIOUS PRIORITY CAPACITY",
    "serve-check REPO IDENTITY SUITE",
    "ready-runner SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH REPORTS [--build-cache DIR | --kvm DIR [--vm-memory-mib MIB]]",
    "work-checks SUITE live -- RUNNER [ARG ...] --connect TRANSPORT [ARG ...]",
    "work-checks SUITE once|SECONDS [--pause-file PATH] [--when PROBE] -- RUNNER [ARG ...] --connect TRANSPORT [ARG ...]",
    "check-queue REPO IDENTITY SUITE once|SECONDS -- PROGRAM [ARG ...]",
    "run-check REPO SUITE [TICKET JOB running|fail|canceled] -- PROGRAM [ARG ...]",
    "retry-check REPO SUITE TICKET JOB running|fail|canceled",
    "free-checks REPO",
    "complete-check REPO JOB pass|fail EVIDENCE",
    "job-log REPO BRANCH REV:TIP CONTEXT",
    "queue REPO",
    "review-scgi REPO HOST ACTOR RUN [--passkeys DIR [--appliance-keys]]",
    "register-passkey RUN CODE",
    "revoke-passkeys RUN",
    "pair-review RUN CODE",
    "revoke-review RUN",
    "reviews REPO BRANCH [PLACE]",
    "comment REPO BRANCH [hold]",
    "lift-hold REPO BRANCH",
    "review-request REPO BRANCH",
    "review-auto REPO",
    "set-review-auto REPO PREVIOUS on|off",
    "reviewer check DIR",
    "reviewer serve [DIR [once]] [--machine NAME]",
    "review-cgi REPO HOST ACTOR",
    "comment REPO TICKET PREVIOUS STEP FILE old|new LINE",
    "feedback REPO TICKET",
    "request-changes REPO TICKET COUNT",
    "review-audit REPO TICKET",
    "submission-log REPO BRANCH",
    "publish-live REPO NAME SECONDS -- PROGRAM [ARG ...]",
    "publish-queue REPO NAME -- PROGRAM [ARG ...]",
    "publish|publish-through REPO NAME TICKET RESULT PREVIOUS -- PROGRAM [ARG ...]",
    "add-mirror REPO NAME TICKET RESULT OLD -- PROGRAM [ARG ...]",
    "mirrors REPO [AFTER]",
    "mirror-status REPO NAME",
    "resume-mirror REPO NAME TOKEN -- PROGRAM [ARG ...]",
    "mirror-log REPO NAME [AFTER]",
    "landed-bundle REPO TICKET RESULT",
    "landing-log REPO [AFTER]",
    "landing-policy REPO",
    "land-when-ready REPO TICKET RESULT",
    "cancel-landing REPO APPROVAL",
    "hold-landing REPO APPROVAL",
    "release-landing REPO APPROVAL [TICKET]",
    "front-landing REPO APPROVAL",
    "standing-approvals REPO",
    "pause-landing REPO",
    "resume-landing REPO",
    "land-ready REPO",
    "land REPO TICKET RESULT",
    "approve|land REPO NAME[:TIP]",
    "land-when-ready REPO NAME[:TIP]...",
    "land-when-ready REPO --all",
    "override-checks REPO NAME[:TIP] REASON...",
    "land-now REPO NAME[:TIP]... -- REASON...",
    "accept-review REPO NAME[:TIP]... [-- REASON...]",
    "unaccept-review REPO NAME[:TIP]...",
    "candidate-bundle|candidate-diff|candidate-diff-series|candidate-series REPO TICKET",
    "approve REPO TICKET RESULT ATTEMPT EVIDENCE [RECORD_ATTEMPT RECORD_EVIDENCE]",
    "approve REPO TICKET RESULT 0 -",
    "override-checks REPO TICKET RESULT REASON...",
    "set-main REPO BRANCH EXPECTED REASON...",
    "main-size REPO",
    "repack-main REPO",
    "candidate-status REPO TICKET",
    "prepare REPO BRANCH REV:TIP AGAINST THROUGH COMMITTER PREVIOUS",
    "candidate-log REPO BRANCH REV:TIP",
    "main-policy REPO",
    "protect-main REPO EXPECTED PREVIOUS branch|candidate|split SUITE",
    "start-check REPO BRANCH REV:TIP CONTEXT PREVIOUS",
    "finish-check REPO BRANCH REV:TIP CONTEXT ATTEMPT pass|fail EVIDENCE",
    "check-status REPO BRANCH REV:TIP CONTEXT",
    "check-log REPO BRANCH REV:TIP CONTEXT",
    "triage REPO CONTEXT",
    "mark-review REPO BRANCH REV:TIP PREVIOUS pending|deferred|changes|rejected",
    "review-log REPO BRANCH REV:TIP",
    "upload-ref REF REPO",
    "receive-pack REF REPO",
    "set-agent REPO NAME PREVIOUS BRANCH|PREFIX/ off|write|trusted-sha1",
    "agents REPO",
    "agent-pushes REPO [AFTER]",
    "assign-task REPO NAME GRANT START BUILDER WORKSPACE SESSION",
    "task REPO NAME VERSION",
    "ssh REPO PROJECT NAME",
    "ssh-reviewer REPO PROJECT NAME",
    "add-key REPO ROLE... KEY [LABEL]",
    "remove-key REPO KEY|SHA256:FINGERPRINT",
    "list-keys REPO",
    "sync-keys REPO FILE",
];

/// What a forced key command runs for others, whose words the caller did not
/// write.
const SERVED: &[&str] = &["-c", "ssh", "ssh-reviewer", "serve-ready", "serve-builder"];

/// The words of `form` after its first, if that names `command`.
fn after<'a>(form: &'a str, command: &str) -> Option<&'a str> {
    let (names, words) = form.split_once(' ').unwrap_or((form, ""));
    names
        .split('|')
        .any(|name| name == command)
        .then_some(words)
}

/// Say how `command` is called, or without one, all that there is.
/// `forwarded` says that it came over ssh, where the forge adds its own first
/// word: the repository or the review service's directory.
pub(super) fn write(
    command: Option<&str>,
    forwarded: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let Some(command) = command else {
        for (at, form) in FORMS.iter().enumerate() {
            let start = if at == 0 { "usage:" } else { "      " };
            writeln!(out, "{start} td-forge {form}")?;
        }
        return Ok(());
    };
    if forwarded && SERVED.contains(&command) {
        return writeln!(out, "usage: wrong or missing words in the request");
    }
    let mut start = "usage:";
    for words in FORMS.iter().filter_map(|form| after(form, command)) {
        let own = |words: &'static str| match words.split_once(' ').unwrap_or((words, "")) {
            ("REPO" | "RUN", rest) => rest,
            _ => words,
        };
        let (program, words) = match forwarded {
            true => ("", own(words)),
            false => ("td-forge ", words),
        };
        let gap = if words.is_empty() { "" } else { " " };
        writeln!(out, "{start} {program}{command}{gap}{words}")?;
        start = "      ";
    }
    if start == "usage:" {
        writeln!(out, "usage: no such command; td-forge alone lists them")?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn said(command: Option<&str>, forwarded: bool) -> String {
        let mut out = Vec::new();
        write(command, forwarded, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_wrong_call_shows_that_command_only() {
        assert_eq!(
            said(Some("land-when-ready"), true),
            "usage: land-when-ready TICKET RESULT\n       \
             land-when-ready NAME[:TIP]...\n       land-when-ready --all\n"
        );
        assert_eq!(
            said(Some("land"), false),
            "usage: td-forge land REPO TICKET RESULT\n       \
             td-forge land REPO NAME[:TIP]\n"
        );
        assert_eq!(said(Some("queue"), true), "usage: queue\n");
        assert_eq!(said(Some("pair-review"), true), "usage: pair-review CODE\n");
        assert_eq!(said(Some("worker"), false).lines().count(), 7);
        assert!(said(Some("lan"), false).contains("no such command"));
        for served in SERVED {
            assert!(!said(Some(served), true).contains(served));
        }
    }

    #[test]
    fn without_a_command_all_are_listed() {
        let all = said(None, false);
        assert_eq!(all.lines().count(), FORMS.len());
        assert!(all.starts_with("usage: td-forge upload-pack "));
        for form in FORMS {
            assert!(all.contains(form) && !form.contains("  "), "{form}");
        }
    }

    #[test]
    fn what_the_operator_may_send_has_a_form() {
        let forwarded = crate::appliance::FORWARDED.iter();
        for command in forwarded.chain(crate::repository::issues::COMMANDS) {
            assert!(!said(Some(command), true).contains("no such"), "{command}");
        }
    }
}
