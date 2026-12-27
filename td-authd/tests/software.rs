#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
use super::*;
use std::thread;

impl Requests {
    fn answer(&mut self, owner: u32, request: Request) -> Vec<u8> {
        self.answer_into(owner, request, &mut [0; FRAME_BYTES])
            .to_vec()
    }
    fn installed(&mut self, owner: u32) -> Vec<u8> {
        self.installed_into(owner, &mut [0; FRAME_BYTES]).to_vec()
    }
}

const RECORD: &[u8] = b"format=1\nname=firefox\nkind=flathub\ncurrent=none\nprevious=none\n\
checked=never\nrefused=none\nprogress=none\n";

#[test]
fn a_request_is_a_verb_byte_and_a_name_in_the_registry_grammar() {
    for (byte, verb) in [
        (0, Verb::Status),
        (1, Verb::Install),
        (2, Verb::Update),
        (3, Verb::Remove),
        (4, Verb::DeleteData),
    ] {
        let request = Request::decode(&[&[byte][..], b"firefox"].concat()).unwrap();
        assert_eq!(request.verb, verb);
        assert_eq!(request.name, "firefox");
        assert_eq!(verb_byte(verb), byte);
    }
    let long = "a".repeat(65);
    for bad in [
        &[][..],
        &[0],
        &[5, b'f'],
        &[0xff, b'f'],
        b"\0Firefox",
        b"\0../firefox",
        b"\0fire fox",
        b"\0-firefox",
        b"\0firefox\n",
        &[0, 0xff],
        [&[0][..], long.as_bytes()].concat().as_slice(),
    ] {
        assert!(Request::decode(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_operation_is_roots_own_with_only_the_name_from_the_peer() {
    let command = operation(1000, "firefox", Verb::DeleteData);
    assert_eq!(command.get_program(), "/bin/td-authd");
    let args: Vec<&str> = command.get_args().map(|s| s.to_str().unwrap()).collect();
    assert_eq!(
        args,
        ["application-cache", "1000", "firefox", "delete-data"]
    );
    assert_eq!(
        operation(1000, "mail", Verb::Install)
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>(),
        ["application-cache", "1000", "mail", "install"]
    );
}

#[test]
fn a_refusal_is_the_operations_last_line_without_its_prefix() {
    assert_eq!(
        reason(b"noise\ntd-authd: td-app update firefox: exit status: 1: no route\n"),
        "td-app update firefox: exit status: 1: no route"
    );
    assert_eq!(reason(b""), "the operation failed");
    assert_eq!(reason(b"a\tb\x1b\n"), "a?b?");
    assert_eq!(reason(&[b'x'; 900]).len(), REASON_BYTES);
}

/// What the fixture writes on its stdin socket, by selector.
#[test]
#[ignore = "exec-only application request output fixture"]
fn output_fixture() {
    use std::os::fd::AsFd;
    let mut wire = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
    let mut selector = [0];
    wire.read_exact(&mut selector).unwrap();
    match selector[0] {
        0 => wire.write_all(RECORD).unwrap(),
        1 => {
            wire.write_all(b"td-authd: td-app update firefox: exit status: 1: refused\n")
                .unwrap();
            std::process::exit(1);
        }
        3 => wire
            .write_all(
                String::from_utf8_lossy(RECORD)
                    .replace("name=firefox", "name=mail")
                    .as_bytes(),
            )
            .unwrap(),
        4 => wire.write_all(&[b'x'; 5000]).unwrap(),
        5 => {}
        6 => {
            // Leaves a process holding the output open, then exits: the
            // leftover is init's to reap.
            wire.write_all(RECORD).unwrap();
            #[allow(clippy::zombie_processes)]
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "software::tests::output_fixture", "--ignored"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
        }
        7 => {
            wire.write_all(&[b'.'; 3 * READ_BUDGET]).unwrap();
            wire.write_all(b"\ntd-authd: the last line\n").unwrap();
            std::process::exit(1);
        }
        _ => thread::sleep(Duration::from_secs(30)),
    }
}

/// The fixture standing in for the operation: by name and verb, a record,
/// a refusal, a run that does not end, another's record, an oversized one,
/// a quiet success, a record whose output a leftover process holds, or a
/// refusal after much noise.
fn fixture(_owner: u32, name: &str, verb: Verb) -> Result<Run, String> {
    let selector = match (name, verb) {
        ("firefox", Verb::Status) => 0,
        ("broken", _) => 1,
        ("other", Verb::Status) => 3,
        ("big", Verb::Status) => 4,
        ("quick", _) => 5,
        ("lingering", _) => 6,
        ("noisy", _) => 7,
        _ => 2,
    };
    let (mut wire, endpoint) = UnixStream::pair().unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "software::tests::output_fixture", "--ignored"])
        .stdin(Stdio::from(OwnedFd::from(endpoint)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wire.write_all(&[selector]).unwrap();
    Run::new(child, wire, verb)
}

fn status(name: &str) -> Request {
    Request {
        verb: Verb::Status,
        name: name.into(),
    }
}

fn install(name: &str) -> Request {
    Request {
        verb: Verb::Install,
        name: name.into(),
    }
}

/// Gives `name` a recent read that shows no writer, as a status would.
fn fresh(requests: &mut Requests, name: &str) {
    let entry = Requests::entry(&mut requests.entries, name).unwrap();
    entry.record = Record::Read(RECORD.to_vec(), Instant::now(), Found::default());
    entry.finished = Some(Instant::now());
}

/// Asks until the answer is no longer `from`, for at most ten seconds.
fn answer_after(requests: &mut Requests, request: &Request, from: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let answer = requests.answer(1000, request.clone());
        if answer != from {
            return answer;
        }
        assert!(Instant::now() < deadline, "still {from:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Reaps until nothing runs for `name`, for at most ten seconds.
fn settle(requests: &mut Requests, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !requests.entries[name].idle() {
        assert!(Instant::now() < deadline, "{name} still runs");
        thread::sleep(Duration::from_millis(10));
        requests.advance();
    }
}

/// Kills every fixture still running.
fn stop(requests: &mut Requests) {
    for entry in requests.entries.values_mut() {
        for run in entry
            .operation
            .iter_mut()
            .map(|(_, run)| run)
            .chain(entry.reading.iter_mut())
        {
            let _ = run.child.kill();
            let _ = run.child.wait();
        }
    }
}

#[test]
fn a_status_answers_the_last_read_while_the_next_runs() {
    let mut requests = Requests::with_starter(fixture);
    // Nothing read yet; the read is under way.
    assert_eq!(
        requests.answer(1000, status("firefox")),
        [0x87, 0, 0, 0, 0, 0]
    );
    let answer = answer_after(&mut requests, &status("firefox"), &[0x87, 0, 0, 0, 0, 0]);
    assert_eq!(answer, [&[0x87, 0, 0, 0, 0, 1][..], RECORD].concat());
    // Within the interval no read starts again.
    assert!(requests.entries["firefox"].reading.is_none());
    assert_eq!(requests.answer(1000, status("firefox")), answer);
    assert!(requests.entries["firefox"].reading.is_none());
    // Once it is over, one does.
    requests.entries.get_mut("firefox").unwrap().began = Some(Instant::now() - STATUS_INTERVAL);
    assert_eq!(requests.answer(1000, status("firefox")), answer);
    assert!(requests.entries["firefox"].reading.is_some());
    stop(&mut requests);
}

#[test]
fn only_a_record_for_the_name_that_fits_a_frame_is_relayed() {
    let mut requests = Requests::with_starter(fixture);
    for name in ["other", "big"] {
        requests.answer(1000, status(name));
        assert_eq!(
            answer_after(&mut requests, &status(name), &[0x87, 0, 0, 0, 0, 0]),
            [0x87, 0, 0, 0, 0, 3],
            "{name}"
        );
    }
    assert!(checked("firefox", RECORD).is_some());
    assert!(checked("firefox", b"format=1\nname=firefox\nkind=image\n").is_some());
    assert!(checked("mail", RECORD).is_none());
    assert!(checked("firefox", &RECORD[1..]).is_none());
}

#[test]
fn one_operation_runs_per_name_and_its_outcome_stays_to_be_read() {
    let mut requests = Requests::with_starter(fixture);
    fresh(&mut requests, "firefox");
    assert_eq!(requests.answer(1000, install("firefox")), [0x86]);
    assert_eq!(requests.answer(1000, install("firefox")), [0xff, 1]);
    let update = Request {
        verb: Verb::Update,
        name: "firefox".into(),
    };
    assert_eq!(requests.answer(1000, update), [0xff, 1]);
    // A status read runs beside it, as td-app's takes no lock.
    let answer = answer_after(&mut requests, &status("firefox"), &[0x87, 1, 0, 0, 0, 0]);
    assert_eq!(answer, [&[0x87, 1, 0, 0, 0, 1][..], RECORD].concat());
    // Another name is not held by it; its success is read back.
    fresh(&mut requests, "quick");
    assert_eq!(requests.answer(1000, install("quick")), [0x86]);
    settle(&mut requests, "quick");
    requests.answer(1000, status("quick"));
    settle(&mut requests, "quick");
    // The quiet fixture's empty record is no record.
    assert_eq!(
        requests.answer(1000, status("quick")),
        [0x87, 0, 1, 0, 0, 3]
    );
    stop(&mut requests);
}

#[test]
fn a_failed_operation_reports_its_refusal_and_frees_the_name() {
    let mut requests = Requests::with_starter(fixture);
    fresh(&mut requests, "broken");
    assert_eq!(requests.answer(1000, install("broken")), [0x86]);
    settle(&mut requests, "broken");
    let reason = b"td-app update firefox: exit status: 1: refused";
    let answer = requests.answer(1000, status("broken"));
    let mut wanted = vec![0x87, 0, 1, 1, reason.len() as u8];
    wanted.extend_from_slice(reason);
    assert_eq!(answer.get(..wanted.len()), Some(wanted.as_slice()));
    // Free again: the next request starts on a newer read.
    settle(&mut requests, "broken");
    fresh(&mut requests, "broken");
    assert_eq!(requests.answer(1000, install("broken")), [0x86]);
    stop(&mut requests);
}

#[test]
fn a_record_read_before_an_operation_ended_is_marked_older_and_read_again() {
    let mut requests = Requests::with_starter(fixture);
    requests.answer(1000, status("firefox"));
    answer_after(&mut requests, &status("firefox"), &[0x87, 0, 0, 0, 0, 0]);
    let entry = requests.entries.get_mut("firefox").unwrap();
    entry.last = Some((Verb::Install, None));
    entry.ended = Some(Instant::now());
    // The answer is the old record, marked, and a read starts at once.
    let answer = requests.answer(1000, status("firefox"));
    assert_eq!(answer, [&[0x87, 0, 1, 0, 0, 2][..], RECORD].concat());
    assert!(requests.entries["firefox"].reading.is_some());
    let fresh = answer_after(&mut requests, &status("firefox"), &answer);
    assert_eq!(fresh, [&[0x87, 0, 1, 0, 0, 1][..], RECORD].concat());
    stop(&mut requests);
}

#[test]
fn the_idlest_idle_name_makes_room_and_busy_ones_never_do() {
    let mut requests = Requests::with_starter(fixture);
    let names: Vec<String> = (0..NAMES).map(|n| format!("busy{n}")).collect();
    for name in &names {
        fresh(&mut requests, name);
        assert_eq!(requests.answer(1000, install(name)), [0x86]);
    }
    assert_eq!(requests.answer(1000, status("firefox")), [0xff, 4]);
    assert!(!requests.entries.contains_key("firefox"));
    stop(&mut requests);
    // Ended, but named within the interval: still kept.
    requests.advance();
    assert!(requests.entries.values().all(Entry::idle));
    assert_eq!(requests.answer(1000, status("firefox")), [0xff, 4]);
    // Once unnamed for the interval, the oldest is forgotten for the new
    // name.
    for (age, name) in names.iter().rev().enumerate() {
        let used = Instant::now() - STATUS_INTERVAL - Duration::from_millis(age as u64);
        requests.entries.get_mut(name).unwrap().used = used;
    }
    requests.answer(1000, status("firefox"));
    assert!(requests.entries.contains_key("firefox"));
    assert!(!requests.entries.contains_key("busy0"));
    assert_eq!(requests.entries.len(), NAMES);
    stop(&mut requests);
}

#[test]
fn an_operation_starts_only_on_a_recent_read_that_shows_no_writer() {
    let mut requests = Requests::with_starter(fixture);
    // Nothing read: refused, and the read starts.
    assert_eq!(requests.answer(1000, install("firefox")), [0xff, 5]);
    assert!(requests.entries["firefox"].reading.is_some());
    answer_after(&mut requests, &status("firefox"), &[0x87, 0, 0, 0, 0, 0]);
    let entry = requests.entries.get_mut("firefox").unwrap();
    // A writer root did not start, `0e`'s check or td-jail's.
    entry.record = Record::Read(
        RECORD.to_vec(),
        Instant::now(),
        Found {
            writer: true,
            installed: false,
        },
    );
    entry.finished = Some(Instant::now());
    assert_eq!(requests.answer(1000, install("firefox")), [0xff, 1]);
    // Root's own operation, ended since that read, was the writer.
    let entry = requests.entries.get_mut("firefox").unwrap();
    entry.reading = None;
    entry.ended = Some(Instant::now());
    entry.began = Some(Instant::now());
    assert_eq!(requests.answer(1000, install("firefox")), [0x86]);
    stop(&mut requests);
    // A read that ended longer than FRESH ago is no ground either,
    // however long it ran.
    let mut requests = Requests::with_starter(fixture);
    fresh(&mut requests, "firefox");
    let entry = Requests::entry(&mut requests.entries, "firefox").unwrap();
    entry.record = Record::Read(
        RECORD.to_vec(),
        Instant::now() - 2 * FRESH,
        Found::default(),
    );
    entry.finished = Some(Instant::now() - FRESH);
    assert_eq!(requests.answer(1000, install("firefox")), [0xff, 5]);
    stop(&mut requests);
    // One that began long ago but ended just now is.
    let mut requests = Requests::with_starter(fixture);
    fresh(&mut requests, "firefox");
    let entry = Requests::entry(&mut requests.entries, "firefox").unwrap();
    entry.record = Record::Read(
        RECORD.to_vec(),
        Instant::now() - 2 * FRESH,
        Found::default(),
    );
    assert_eq!(requests.answer(1000, install("firefox")), [0x86]);
    stop(&mut requests);
}

#[test]
fn a_recent_failed_read_admits_an_operation_so_remove_can_repair() {
    let mut requests = Requests::with_starter(fixture);
    // The broken fixture's status fails: refused until that read ends.
    assert_eq!(requests.answer(1000, install("broken")), [0xff, 5]);
    settle(&mut requests, "broken");
    assert!(matches!(
        requests.entries["broken"].record,
        Record::Failed(_)
    ));
    let remove = Request {
        verb: Verb::Remove,
        name: "broken".into(),
    };
    assert_eq!(requests.answer(1000, remove.clone()), [0x86]);
    settle(&mut requests, "broken");
    // Long after, a failed read is no ground.
    requests.entries.get_mut("broken").unwrap().finished = Some(Instant::now() - FRESH);
    assert_eq!(requests.answer(1000, remove), [0xff, 5]);
    stop(&mut requests);
}

#[test]
fn a_record_held_open_after_its_operation_exits_ends_after_the_grace() {
    let mut requests = Requests::with_starter(fixture);
    let began = Instant::now();
    requests.answer(1000, status("lingering"));
    let answer = answer_after(&mut requests, &status("lingering"), &[0x87, 0, 0, 0, 0, 0]);
    // Whether it read all of it is unknown, so it is no record; the name
    // was never held until the backstop.
    assert_eq!(answer, [0x87, 0, 0, 0, 0, 3]);
    assert!(began.elapsed() >= EXIT_GRACE);
    stop(&mut requests);
}

#[test]
fn a_noisy_refusal_keeps_its_tail_and_reports_the_last_line() {
    let mut requests = Requests::with_starter(fixture);
    fresh(&mut requests, "noisy");
    assert_eq!(requests.answer(1000, install("noisy")), [0x86]);
    settle(&mut requests, "noisy");
    let entry = &requests.entries["noisy"];
    assert_eq!(
        entry.last,
        Some((Verb::Install, Some("the last line".to_string())))
    );
}

/// Writes a record on stdout and a refusal on stderr, as the operation
/// does, through `Run::start`'s own descriptors.
#[test]
#[ignore = "exec-only application request streams fixture"]
fn streams_fixture() {
    std::io::stdout().write_all(RECORD).unwrap();
    std::io::stdout().flush().unwrap();
    std::io::stderr()
        .write_all(b"td-authd: on stderr\n")
        .unwrap();
    std::process::exit(0);
}

#[test]
fn a_status_reads_stdout_and_an_operation_stderr() {
    let streams = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "software::tests::streams_fixture",
            "--ignored",
            "--nocapture",
        ]);
        command
    };
    let ended = |verb| {
        let mut run = Run::start(streams(), verb).unwrap();
        let bound = run.deadline;
        let deadline = Instant::now() + Duration::from_secs(10);
        let ended = loop {
            match run.advance() {
                Ended::Running => {}
                Ended::Exited(output, success) => break (output, success),
                Ended::Lost => panic!("lost"),
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        // Only what an install or update writes renews the authority's.
        let renewed = matches!(verb, Verb::Install | Verb::Update);
        assert_eq!(run.deadline > bound, renewed, "{verb:?}");
        ended
    };
    let (out, success) = ended(Verb::Status);
    assert!(success);
    assert!(out.ends_with(RECORD), "{}", String::from_utf8_lossy(&out));
    assert!(!out.windows(9).any(|w| w == b"on stderr"));
    for verb in [Verb::Remove, Verb::Install] {
        let (err, _) = ended(verb);
        assert_eq!(err, b"td-authd: on stderr\n");
    }
}

/// The authority never ends an operation before its own bound and the
/// backstop. Each run of td-app has a whole hour of silence, so the
/// authority's must begin with each, not only with the first.
#[test]
fn a_later_run_has_its_whole_bound_from_the_authority_too() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "application_cache::tests::two_runs_fixture",
        "--ignored",
    ]);
    let began = Instant::now();
    let mut run = Run::start(command, Verb::Install).unwrap();
    let output = loop {
        match run.advance() {
            Ended::Running => {}
            Ended::Exited(output, success) => {
                assert!(success);
                break output;
            }
            Ended::Lost => panic!("lost"),
        }
        assert!(began.elapsed() < Duration::from_secs(60));
        thread::sleep(Duration::from_millis(10));
    };
    let output = String::from_utf8(output).unwrap();
    assert_eq!(
        output,
        "td-authd: td-app first begins\ntd-authd: td-app second begins\n"
    );
    // The second began when the first's silent second was over.
    let second = began + Duration::from_secs(1);
    assert!(run.deadline >= second + Verb::Install.lifetime() + BACKSTOP);
}

#[test]
fn the_registry_is_read_exactly_as_the_builder_writes_it() {
    assert_eq!(
        registry_names(
            &allocation::Alloc::UNLIMITED,
            "firefox\t/td/store/a-firefox\nmail\t/td/store/b-mail\n"
        )
        .unwrap(),
        ["firefox", "mail"]
    );
    assert!(registry_names(&allocation::Alloc::new(0), "")
        .unwrap()
        .is_empty());
    let text = "mail\t/a\nfirefox\t/b\n";
    for n in 0..3 {
        assert_eq!(
            registry_names(&allocation::Alloc::new(n), text).unwrap_err(),
            ""
        );
    }
    assert_eq!(
        registry_names(&allocation::Alloc::new(3), text).unwrap(),
        ["mail", "firefox"]
    );
    // The builder's wider identity grammar: kept out, as no request can
    // name it, while its line still counts.
    assert_eq!(
        registry_names(
            &allocation::Alloc::UNLIMITED,
            "7zip\t/p\nFoo\t/q\nmail\t/r\n"
        )
        .unwrap(),
        ["mail"]
    );
    let many: String = (0..REGISTRY_NAMES)
        .map(|n| format!("app{n}\t/p\n"))
        .collect();
    assert_eq!(
        registry_names(&allocation::Alloc::UNLIMITED, &many)
            .unwrap()
            .len(),
        REGISTRY_NAMES
    );
    for bad in [
        "firefox\t/td/store/a",
        "firefox\n",
        "firefox\t\n",
        "\t/p\n",
        "firefox\t/p\r\n",
        "firefox\t/p\n\n",
        "Foo\t/p\nFoo\t/q\n",
        "firefox\t/p\tx\n",
        "firefox\t/p\nfirefox\t/q\n",
        &format!("{many}one\t/p\n"),
    ] {
        assert!(
            registry_names(&allocation::Alloc::UNLIMITED, bad).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn registry_reads_enforce_the_file_and_session_limits() {
    let policy = allocation::Alloc::UNLIMITED;
    let row = b"mail\t/a\n";
    struct Interrupted<'a>(&'a [u8], bool);
    impl Read for Interrupted<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.1) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.read(bytes)
        }
    }
    assert_eq!(
        read_registry(&policy, Interrupted(row, true)).unwrap(),
        ["mail"]
    );
    assert!(read_registry(&policy, &[0xff][..])
        .unwrap_err()
        .contains(REGISTRY));
    let mut full = format!("mail\t{}\n", "a".repeat(REGISTRY_BYTES - 6));
    assert_eq!(read_registry(&policy, full.as_bytes()).unwrap(), ["mail"]);
    full.push('\n');
    assert_eq!(
        read_registry(&policy, full.as_bytes()).unwrap_err(),
        "the application registry is malformed"
    );
    assert_eq!(
        registry_names(&policy, "mail\t/a\nmail\t/b\nfreedesktop-sdk-25-08\t/c\n").unwrap_err(),
        "the application registry is malformed"
    );
    for attempts in 0..=3 {
        let mut requests = Requests::with(
            allocation::Alloc::new(attempts),
            fixture,
            |admission| read_registry(admission, b"mail\t/a\n".as_slice()),
            |_| false,
        );
        if attempts < 3 {
            assert_eq!(requests.installed(1000), [0xff, 2]);
            assert!(requests.registry.is_none());
            assert!(requests.entries.is_empty());
        } else {
            assert_eq!(requests.installed(1000), [0x88, 0]);
            assert_eq!(requests.registry().unwrap(), ["mail"]);
        }
    }
}

/// An installed record: `current` holds a generation.
fn installed_record(name: &str) -> Vec<u8> {
    let commit = "a".repeat(64);
    let deploy = |exact_ref: &str| flathub_app::DeployStatus {
        row: flathub_app::Admitted {
            exact_ref: exact_ref.into(),
            commit: commit.clone(),
            timestamp: 20,
        },
        bytes: Some(300),
    };
    Status {
        name: name.into(),
        cache: Some(flathub_app::CacheStatus {
            current: Some(flathub_app::GenerationStatus {
                generation: 3,
                serves: true,
                application: deploy("app/org.mozilla.firefox/x86_64/stable"),
                runtime: deploy("runtime/org.freedesktop.Platform/x86_64/25.08"),
            }),
            previous: None,
            checked: Some(1_800_000_000),
            refused: None,
            progress: None,
        }),
    }
    .render()
    .into_bytes()
}

#[test]
fn a_read_finds_whether_the_application_is_installed() {
    let (_, found) = checked("firefox", RECORD).unwrap();
    assert_eq!(
        found,
        Found {
            writer: false,
            installed: false
        }
    );
    let (_, found) = checked("firefox", &installed_record("firefox")).unwrap();
    assert!(found.installed && !found.writer);
    let (_, found) = checked("firefox", b"format=1\nname=firefox\nkind=image\n").unwrap();
    assert!(!found.installed);
}

fn registry(_: &dyn allocation::Reservations) -> Result<Vec<String>, String> {
    Ok(vec!["firefox".into(), "mail".into(), "quick".into()])
}

/// Mail is the image's; the rest are Flathub declarations.
fn declared(name: &str) -> bool {
    name != "mail"
}

#[test]
fn the_installed_set_names_each_flathub_declaration_with_its_state() {
    let mut requests = Requests::with(allocation::Alloc::UNLIMITED, fixture, registry, declared);
    // Nothing read: both pending, and their reads start.
    assert_eq!(
        requests.installed(1000),
        [
            &[0x88, 2, PENDING, 7][..],
            b"firefox",
            &[PENDING, 5],
            b"quick"
        ]
        .concat()
    );
    assert!(requests.entries["firefox"].reading.is_some());
    assert!(!requests.entries.contains_key("mail"));
    settle(&mut requests, "firefox");
    settle(&mut requests, "quick");
    // Firefox's record has no `current`; the quiet fixture's read failed:
    // both settled, neither installed.
    assert_eq!(
        requests.installed(1000),
        [&[0x88, 2, 0, 7][..], b"firefox", &[0, 5], b"quick"].concat()
    );
    // Within the interval the set starts no read, as a status would not.
    assert!(requests.entries["firefox"].reading.is_none());
    let entry = requests.entries.get_mut("firefox").unwrap();
    entry.record = Record::Read(
        installed_record("firefox"),
        Instant::now(),
        Found {
            writer: false,
            installed: true,
        },
    );
    let answer = requests.installed(1000);
    assert_eq!(answer.get(2), Some(&INSTALLED));
    // An operation running, or one that ended after the read began, is
    // pending until a read after it ends.
    let entry = requests.entries.get_mut("firefox").unwrap();
    entry.finished = Some(Instant::now());
    assert_eq!(requests.answer(1000, install("firefox")), [0x86]);
    assert_eq!(
        requests.installed(1000).get(2),
        Some(&(INSTALLED | PENDING))
    );
    stop(&mut requests);
    let entry = requests.entries.get_mut("firefox").unwrap();
    entry.operation = None;
    entry.reading = None;
    entry.ended = Some(Instant::now());
    entry.began = Some(Instant::now());
    entry.record = Record::Read(
        installed_record("firefox"),
        Instant::now() - Duration::from_secs(1),
        Found {
            writer: false,
            installed: true,
        },
    );
    let answer = requests.installed(1000);
    assert_eq!(answer.get(2), Some(&(INSTALLED | PENDING)));
    stop(&mut requests);
}

#[test]
fn the_installed_set_reads_the_registry_once_and_fails_without_it() {
    let mut requests = Requests::with(
        allocation::Alloc::UNLIMITED,
        fixture,
        |_| Err("no registry".into()),
        declared,
    );
    assert_eq!(requests.installed(1000), [0xff, 2]);
    assert!(requests.entries.is_empty());
    let mut requests = Requests::with(allocation::Alloc::UNLIMITED, fixture, registry, declared);
    requests.installed(1000);
    // Replaced by one that would fail, the names already read stand.
    requests.load = |_| Err("unread".into());
    assert_eq!(requests.installed(1000).get(..2), Some(&[0x88, 2][..]));
    stop(&mut requests);
}

#[test]
fn a_declaration_root_has_no_room_to_follow_is_pending() {
    let mut requests = Requests::with(allocation::Alloc::UNLIMITED, fixture, registry, declared);
    for n in 0..NAMES {
        let name = format!("busy{n}");
        fresh(&mut requests, &name);
        assert_eq!(requests.answer(1000, install(&name)), [0x86]);
    }
    assert_eq!(
        requests.installed(1000),
        [
            &[0x88, 2, PENDING, 7][..],
            b"firefox",
            &[PENDING, 5],
            b"quick"
        ]
        .concat()
    );
    stop(&mut requests);
}

/// Every Flathub declaration fits the names root follows, so the set never
/// leaves one out, and the answer fits a frame however long their names.
#[test]
fn the_flathub_declarations_fit_the_set_and_a_frame() {
    const { assert!(2 + NAMES * (2 + 64) <= FRAME_BYTES) };
    // Half, so the set never fills what root follows for td-software.
    assert!(flathub_app::FLATHUB_SOURCES.len() <= NAMES / 2);
}

#[test]
fn a_failed_read_before_an_operation_ended_is_pending() {
    let mut requests = Requests::with(allocation::Alloc::UNLIMITED, fixture, registry, declared);
    requests.installed(1000);
    settle(&mut requests, "firefox");
    settle(&mut requests, "quick");
    // The quiet fixture's read failed: settled, not installed.
    let quick = |requests: &mut Requests| {
        let answer = requests.installed(1000);
        answer.get(answer.len() - 7).copied()
    };
    assert_eq!(quick(&mut requests), Some(0));
    // A read that began before an operation ended and failed after it:
    // what the next read says is still to come.
    let entry = requests.entries.get_mut("quick").unwrap();
    entry.record = Record::Failed(Instant::now() - Duration::from_secs(2));
    entry.ended = Some(Instant::now() - Duration::from_secs(1));
    entry.finished = Some(Instant::now());
    entry.began = Some(Instant::now());
    assert_eq!(quick(&mut requests), Some(PENDING));
    stop(&mut requests);
}

#[test]
fn more_declarations_than_root_follows_answers_no_set() {
    let mut requests = Requests::with(
        allocation::Alloc::UNLIMITED,
        fixture,
        |_| Ok((0..=NAMES).map(|n| format!("app{n}")).collect()),
        |_| true,
    );
    assert_eq!(requests.installed(1000), [0xff, 2]);
    assert!(requests.entries.is_empty());
}

#[test]
fn runtime_requests_use_the_fixed_runtime_operation_and_typed_status() {
    let name = "freedesktop-sdk-25-08";
    for verb in [Verb::Install, Verb::Update, Verb::Remove, Verb::Status] {
        let command = operation(1000, name, verb);
        assert_eq!(command.get_program(), "/bin/td-authd");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["runtime-cache", name, verb.word()]
        );
    }
    let record = flathub_app::RuntimeStatus {
        name: name.into(),
        current: None,
        previous: None,
        checked: None,
        refused: None,
        progress: Some(flathub_app::Progress::idle(flathub_app::Stage::Fetch)),
    }
    .render();
    let (_, found) = checked(name, record.as_bytes()).unwrap();
    assert!(found.writer);
    assert!(!found.installed);
    assert!(checked("firefox", record.as_bytes()).is_none());
    assert!(checked("freedesktop-platform-25-08", record.as_bytes()).is_none());
    assert!(checked(name, RECORD).is_none());
    let mut requests = Requests::with_starter(fixture);
    assert_eq!(
        requests.answer(
            1000,
            Request {
                name: name.into(),
                verb: Verb::DeleteData
            }
        ),
        [0xff, 3]
    );
    assert!(requests.entries.is_empty());
    let text = format!("{name}\t/td/store/app\n");
    assert_eq!(
        registry_names(&allocation::Alloc::UNLIMITED, &text).unwrap_err(),
        "an application name conflicts with a runtime"
    );
    assert!(flathub_app::FLATHUB_SOURCES.len() + flathub_app::FLATHUB_RUNTIMES.len() <= NAMES / 2);
}

#[test]
fn runtime_and_application_mutations_exclude_each_other_but_status_does_not() {
    let runtime = "freedesktop-platform-25-08";
    for (first, second) in [("firefox", runtime), (runtime, "firefox")] {
        let mut requests = Requests::with(allocation::Alloc::new(0), fixture, registry, declared);
        fresh(&mut requests, first);
        fresh(&mut requests, second);
        assert_eq!(requests.answer(1000, install(first)), [0x86]);
        let request = install(second);
        assert_eq!(
            requests.answer_into(1000, request, &mut [0xa5; FRAME_BYTES]),
            [0xff, 1]
        );
        assert_eq!(requests.answer(1000, status(second))[0], 0x87);
        // The SDK has another store, so it need not wait on Firefox.
        fresh(&mut requests, "freedesktop-sdk-25-08");
        assert_eq!(
            requests.answer(1000, install("freedesktop-sdk-25-08")),
            [0x86]
        );
        stop(&mut requests);
    }
}

#[test]
fn runtime_refusal_survives_exhausted_reservations() {
    let mut requests = Requests::with(allocation::Alloc::new(0), fixture, registry, declared);
    let request = Request {
        name: "freedesktop-sdk-25-08".into(),
        verb: Verb::DeleteData,
    };
    assert_eq!(
        requests.answer_into(1000, request, &mut [0xa5; FRAME_BYTES]),
        [0xff, 3]
    );
}
