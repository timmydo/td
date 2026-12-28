//! `td-mux connect` with an ssh that writes down what it was given, and over a
//! real one.
use super::*;
use std::{path::Path, process::Stdio};

#[path = "../../../td-mux-core/src/link_table.rs"]
mod table;

/// A home whose `ssh` records its arguments, a line each, and ends as told.
struct Desk(Home);

impl Desk {
    fn new(config: &str) -> Self {
        let home = Home::new();
        let dir = home.0.path();
        for name in ["bin", ".ssh"] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        let ssh = dir.join("bin/ssh");
        fs::write(
            &ssh,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/given\"\nexit \"$(cat \"$HOME/end\")\"\n",
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.join(".ssh/config");
        fs::write(&file, config).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let desk = Self(home);
        desk.ends(0);
        desk
    }

    fn at(&self, name: &str) -> std::path::PathBuf {
        self.0 .0.join(name)
    }

    fn ends(&self, status: u8) {
        fs::write(self.at("end"), status.to_string()).unwrap();
    }

    fn connect(&self, words: &[&str]) -> Command {
        let mut command = self.0.command(&["connect"]);
        command
            .args(words)
            .env(
                "PATH",
                format!("{}:/bin:/usr/bin", self.at("bin").display()),
            )
            .stdin(Stdio::null());
        command
    }

    /// The status, what a person read, and what ssh was given if it ran.
    fn run(&self, words: &[&str]) -> (i32, String, Option<String>) {
        let _ = fs::remove_file(self.at("given"));
        let result = self.connect(words).output().unwrap();
        (
            result.status.code().unwrap(),
            String::from_utf8(result.stderr).unwrap(),
            fs::read_to_string(self.at("given")).ok(),
        )
    }
}

const CONFIG: &str = "Host work tdbox2\n HostName 127.0.0.1\nHost *\n User tester\n";

#[test]
fn ssh_gets_a_session_or_a_host_and_nothing_else() {
    let desk = Desk::new(CONFIG);
    let session = "-t\n-o\nRemoteCommand=td-mux open codex\n--\ntdbox2\n";
    for words in [
        &["tdbox2", "codex"][..],
        &["td-mux://tdbox2/codex"],
        &["--hold", "tdbox2", "codex"],
    ] {
        assert_eq!(desk.run(words), (0, String::new(), Some(session.into())));
    }
    for words in [&["tdbox2"][..], &["td-mux://tdbox2"]] {
        assert_eq!(
            desk.run(words),
            (0, String::new(), Some("--\ntdbox2\n".into()))
        );
    }
    // As ssh compares names.
    assert_eq!(desk.run(&["TDBOX2"]).2, Some("--\nTDBOX2\n".into()));
}

#[test]
fn every_admitted_link_reaches_ssh_as_its_two_names() {
    let hosts: Vec<_> = table::ADMITTED.iter().map(|(_, host, _)| *host).collect();
    let desk = Desk::new(&format!("Host {}\n", hosts.join(" ")));
    for (link, host, session) in table::ADMITTED {
        let given = match session {
            Some(session) => format!("-t\n-o\nRemoteCommand=td-mux open {session}\n--\n{host}\n"),
            None => format!("--\n{host}\n"),
        };
        assert_eq!(desk.run(&[link]), (0, String::new(), Some(given)), "{link}");
    }
}

#[test]
fn no_ssh_runs_for_a_link_or_names_outside_the_grammar() {
    // A name that is in the configuration is refused by the grammar alone.
    let desk = Desk::new("Host tdbox2 -v _tdbox2 td?ox2 -oProxyCommand=id\n");
    for link in table::REFUSED {
        if link.contains('\0') {
            continue;
        }
        let (status, said, given) = desk.run(&[link]);
        assert_eq!((status, given), (1, None), "{link:?}");
        // One that lacks the scheme is read as a host, and is none.
        assert!(said.contains("usage:"), "{link:?}: {said}");
        let names = link
            .strip_prefix("td-mux://")
            .and_then(|names| names.split_once('/'));
        if let Some((host, session)) = names {
            assert_eq!(desk.run(&[host, session]).2, None, "{link:?}");
        }
    }
    for words in [
        &[][..],
        &["tdbox2", "codex", "more"],
        &["td-mux://tdbox2", "codex"],
        &["codex", "--hold"],
    ] {
        let (status, said, given) = desk.run(words);
        assert_eq!((status, given), (1, None), "{words:?}");
        assert!(said.contains("usage:"), "{words:?}: {said}");
    }
}

#[test]
fn a_machine_the_person_has_not_named_is_told_and_not_asked_for() {
    let desk = Desk::new(CONFIG);
    let refused = |words: &[&str], what: &str| {
        let (status, said, given) = desk.run(words);
        assert_eq!((status, given), (1, None), "{words:?}");
        assert!(said.contains(what), "{said}");
    };
    refused(
        &["td-mux://tdbox9/codex"],
        "    Host tdbox9\n        HostName ADDRESS\n",
    );
    let file = desk.at(".ssh/config");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o620)).unwrap();
    refused(&["tdbox2"], "others can write to it");
    // Not one found from where this runs.
    for home in ["", "."] {
        let mut command = desk.connect(&["tdbox2"]);
        command.env("HOME", home).current_dir(desk.at(""));
        let result = command.output().unwrap();
        let said = String::from_utf8(result.stderr).unwrap();
        assert!(said.contains("HOME is not an absolute path"), "{said}");
    }
    // A link to a file kept elsewhere is followed, as ssh does.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&file, desk.at("kept")).unwrap();
    symlink("../kept", &file).unwrap();
    assert_eq!(desk.run(&["tdbox2"]).0, 0);
    fs::remove_file(&file).unwrap();
    refused(&["tdbox2"], "tdbox2 is not in your SSH settings");
}

#[test]
fn a_failure_is_explained_and_its_status_kept() {
    let desk = Desk::new(CONFIG);
    for (status, session, plain) in [
        (1, "update td on tdbox2", ""),
        (127, "tdbox2 has no td-mux", ""),
        (2, "", ""),
        (255, "", ""),
    ] {
        desk.ends(status);
        for (words, what) in [(&["tdbox2", "codex"][..], session), (&["tdbox2"], plain)] {
            let (code, said, _) = desk.run(words);
            assert_eq!(code, i32::from(status));
            assert!(said.contains(what), "{said}");
            assert_eq!(said.is_empty(), what.is_empty(), "{said}");
        }
    }
}

#[test]
fn a_held_failure_waits_for_enter_and_an_end_of_the_person_s_does_not() {
    let desk = Desk::new(CONFIG);
    for status in [0, 130] {
        desk.ends(status);
        let (code, said, _) = desk.run(&["--hold", "tdbox2", "codex"]);
        assert_eq!((code, said.as_str()), (i32::from(status), ""));
    }
    desk.ends(255);
    for (words, what, enter) in [
        (
            ["--hold", "tdbox2", "codex"],
            "ssh ended with status 255.",
            b"\n",
        ),
        // From a terminal that ssh left raw.
        (
            ["--hold", "tdbox2", "codex"],
            "ssh ended with status 255.",
            b"\r",
        ),
        (["--hold", "tdbox9", "codex"], "HostName ADDRESS", b"\n"),
    ] {
        let mut child = desk
            .connect(&words)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        // Typed ahead, before there was anything to read.
        input.write_all(b"\n\n").unwrap();
        let mut error = child.stderr.take().unwrap();
        let mut said = Vec::new();
        while !said.ends_with(b"Press Enter to close this window. ") {
            let mut byte = [0];
            error.read_exact(&mut byte).unwrap();
            said.push(byte[0]);
        }
        assert!(String::from_utf8(said).unwrap().contains(what));
        thread::sleep(Duration::from_millis(700));
        assert!(child.try_wait().unwrap().is_none(), "{words:?}");
        input.write_all(enter).unwrap();
        assert!(!child.wait().unwrap().success());
    }
}

#[test]
fn open_without_a_way_to_start_enters_a_session_or_says_there_is_none() {
    let home = Home::new();
    let mut absent = home.client(&["open", "demo"]);
    absent.await_output("there is no session of that name here");
    assert_eq!(absent.wait().code(), Some(2));
    home.wait_for("");
    let mut first = home.client(&["new", "demo", "--here"]);
    home.wait_for("demo\tattached\n");
    first.send(b"value=kept\r");
    let mut second = home.client(&["open", "demo"]);
    first.await_output("so this one has left it.");
    assert_eq!(first.wait().code(), Some(0));
    second.send(b"echo now-$value\r");
    second.await_output("now-kept");
    second.send(b"exit 0\r");
    assert!(second.wait().success());
}

#[test]
#[ignore = "set TD_MUX_SSH_BIN to a directory with td-sshd, td-ssh and td-ssh-keygen"]
fn a_link_reaches_the_session_past_a_command_of_the_person_s_own() {
    let home = Home::new();
    let dir = home.0.path();
    // The far login shell, whose td-mux is this one.
    fs::create_dir(dir.join("far")).unwrap();
    symlink(EXE, dir.join("far/td-mux")).unwrap();
    let shell = dir.join("far-shell");
    fs::write(
        &shell,
        "#!/bin/sh\nPATH=$HOME/far:/bin:/usr/bin\nexport PATH\nexec /bin/sh \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = reconnect::Daemon::with_shell(&home, "host", &shell);
    fs::write(dir.join("known"), daemon.known_as(daemon.port)).unwrap();
    let config = dir.join(".ssh/config");
    fs::write(
        &config,
        format!(
            "Host box\n HostName 127.0.0.1\n Port {}\n User tester\n IdentityFile {}/client\n UserKnownHostsFile {}/known\n StrictHostKeyChecking yes\n RemoteCommand echo not-this\n Reconnect yes\n",
            daemon.port,
            dir.display(),
            dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(dir.join("near")).unwrap();
    symlink(reconnect::programs().join("td-ssh"), dir.join("near/ssh")).unwrap();
    let near = dir.join("near-connect");
    fs::write(
        &near,
        format!(
            "#!/bin/sh\nPATH=$HOME/near exec {} connect \"$@\"\n",
            Path::new(EXE).display()
        ),
    )
    .unwrap();
    fs::set_permissions(&near, fs::Permissions::from_mode(0o755)).unwrap();

    let mut absent = home.launch(&near, &["--hold", "td-mux://box/demo"]);
    absent.await_output("there is no session of that name here");
    absent.await_output("Press Enter to close this window.");
    thread::sleep(Duration::from_millis(700));
    absent.send(b"\r");
    assert_eq!(absent.wait().code(), Some(2));

    let mut desk = home.client(&["new", "demo", "--here"]);
    home.wait_for("demo\tattached\n");
    desk.send(b"value=kept\r");
    let mut linked = home.launch(&near, &["td-mux://box/demo"]);
    desk.await_output("so this one has left it.");
    assert_eq!(desk.wait().code(), Some(0));
    linked.send(b"echo now-$value\r");
    linked.await_output("now-kept");
    linked.send(b"exit 0\r");
    assert!(linked.wait().success());
}
