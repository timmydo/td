#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use super::*;
use crate::admission::PRIMARY_UID;
use crate::backoff::tests::Scratch;
use crate::revocation::tests::WAIT;
use std::fs;
use std::os::unix::fs::PermissionsExt;

/// A private directory holding the saved name `saved`, root's place for it
/// in `@var`, and the backoff's directory beside it; removed on drop.
pub(crate) struct Fixture {
    scratch: Scratch,
}

/// The table granting this test's UID, the requester's.
pub(crate) fn granted() -> Result<Table, String> {
    Ok(crate::elevation::tests::granting(
        fs::metadata("/proc/self").unwrap().uid(),
    ))
}

fn refused() -> Result<Table, String> {
    Ok(crate::elevation::tests::granting_only(
        fs::metadata("/proc/self").unwrap().uid(),
        &[elevation::Operation::DeployRollback],
    ))
}

fn missing() -> Result<Table, String> {
    Err("no table".into())
}

impl Fixture {
    pub(crate) fn new(saved: &str) -> Self {
        let fixture = Self {
            scratch: Scratch::new(),
        };
        fixture.save(format!("{saved}\n").as_bytes());
        fixture
    }

    pub(crate) fn save(&self, bytes: &[u8]) {
        let path = self.saved_path();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn saved_path(&self) -> PathBuf {
        self.scratch.path.join("hostname")
    }

    pub(crate) fn saved(&self) -> Vec<u8> {
        fs::read(self.saved_path()).unwrap()
    }

    pub(crate) fn backoff(&self) -> Backoff {
        self.scratch.backoff()
    }

    pub(crate) fn uid(&self) -> u32 {
        self.scratch.owner.0
    }

    fn places(&self, table: fn() -> Result<Table, String>) -> Places {
        Places {
            saved: self.saved_path(),
            owner: self.scratch.owner.0,
            backoff: self.scratch.backoff(),
            table,
            writes: Path::new("/nonexistent"),
        }
    }

    /// An intake of this fixture's owner listening in its directory.
    pub(crate) fn intake(&self, table: fn() -> Result<Table, String>) -> Intake {
        self.intake_for(self.uid(), table)
    }

    fn intake_for(&self, owner: u32, table: fn() -> Result<Table, String>) -> Intake {
        let socket = self.scratch.path.join("intake");
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let metadata = fs::symlink_metadata(&socket).unwrap();
        let places = self.places(table);
        let status = Status {
            entry: places.backoff.read(),
            unwritten: None,
        };
        Intake {
            listener,
            owner,
            places,
            pending: None,
            in_flight: false,
            identity: (metadata.dev(), metadata.ino()),
            status,
        }
    }

    /// A requester connected to `intake` that sends `frame`, and root's
    /// answer: admission byte 02, a refusal's 03 or 04, or none when root
    /// closed the connection.
    pub(crate) fn submit(&self, intake: &mut Intake, frame: &[u8]) -> (UnixStream, Option<u8>) {
        let mut client = UnixStream::connect(self.scratch.path.join("intake")).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let waiting = intake.pending.is_some();
        for _ in 0..4 {
            intake.tick();
        }
        // Admission's five seconds span its synced backoff write; no case
        // that submits a frame is about them, so a request this accepted
        // has `WAIT` until its acknowledgement sets production's next.
        if !waiting {
            if let Some(pending) = intake.pending.as_mut() {
                pending.deadline = Some(Instant::now() + WAIT);
            }
        }
        let mut greeting = [0; 8];
        if client.read_exact(&mut greeting).is_err() {
            return (client, None);
        }
        assert_eq!(&greeting, GREETING);
        client.write_all(frame).unwrap();
        for _ in 0..8 {
            intake.tick();
        }
        let mut answer = [0];
        let answer = client.read_exact(&mut answer).ok().map(|()| answer[0]);
        (client, answer)
    }
}

fn frame(name: &str) -> Vec<u8> {
    [&[u8::try_from(name.len()).unwrap()][..], name.as_bytes()].concat()
}

fn queued(fixture: &Fixture, name: &str) -> (Intake, UnixStream) {
    let mut intake = fixture.intake(granted);
    let (client, answer) = fixture.submit(&mut intake, &frame(name));
    assert_eq!(answer, Some(ADMITTED));
    (intake, client)
}

fn queued_for_consent(fixture: &Fixture, name: &str) -> (Intake, UnixStream) {
    let mut intake = fixture.intake(granted);
    let client = submit_as(fixture, &mut intake, name, PRIMARY_UID);
    (intake, client)
}

/// `name` admitted at `intake`, its requester then standing as UID
/// `requester`: the session's owner 1000, when a test runs as another UID.
pub(crate) fn submit_as(
    fixture: &Fixture,
    intake: &mut Intake,
    name: &str,
    requester: u32,
) -> UnixStream {
    let (client, answer) = fixture.submit(intake, &frame(name));
    assert_eq!(answer, Some(ADMITTED));
    set_consent_requester(intake, requester);
    client
}

fn set_consent_requester(intake: &mut Intake, requester: u32) {
    let peer = intake
        .pending
        .as_mut()
        .and_then(|pending| pending.peer.as_mut())
        .unwrap();
    peer.credentials.uid = requester;
}

impl Fixture {
    /// The backoff's refusal over, its count kept.
    pub(crate) fn lapse(&self) {
        let count = self.backoff().read().unwrap().count();
        self.scratch.write(
            format!(
                "td-authd-backoff-v1\nhostname\t{count}\t{}\n",
                backoff::now().saturating_sub(1)
            )
            .as_bytes(),
        );
    }
}

/// The intake admits only its owner, UID 1000 in production: a peer of
/// another UID is closed before the greeting.
#[test]
fn a_requester_of_another_uid_is_refused() {
    let fixture = Fixture::new("td");
    assert!(Intake::bind(1001).is_err());
    assert!(Intake::bind(0).is_err());
    let (server, _client) = UnixStream::pair().unwrap();
    assert_eq!(
        Pending::new(
            crate::allocation::Alloc::UNLIMITED,
            server,
            fixture.uid().wrapping_add(1)
        )
        .err()
        .unwrap()
        .to_string(),
        "hostname requester has the wrong UID"
    );
    let mut intake = fixture.intake_for(fixture.uid().wrapping_add(1), granted);
    let (_client, answer) = fixture.submit(&mut intake, &frame("my-laptop"));
    assert_eq!(answer, None);
    assert!(intake.pending.is_none());
    assert_eq!(fixture.backoff().read().unwrap(), Entry::default());
}

/// Every frame `Hostname::parse` does not admit, or that is not one
/// length byte and that many bytes, is refused without admission.
#[test]
fn a_malformed_name_is_refused_at_the_intake() {
    let fixture = Fixture::new("td");
    for bad in [
        vec![0],
        [&[64][..], &[b'a'; 64]].concat(),
        frame("UPPER"),
        frame("my laptop"),
        frame("1host"),
        frame("host-"),
        frame("a..b"),
        frame("a/b"),
        vec![2, 0xc3, 0xa9],
        vec![3, b'a', 0, b'b'],
    ] {
        let mut intake = fixture.intake(granted);
        let (_client, answer) = fixture.submit(&mut intake, &bad);
        assert_eq!(answer, None, "{bad:?}");
        assert!(intake.pending.is_none());
        assert_eq!(intake.state(), [0x9f, 0, 0]);
    }
    // The saved name itself is no change.
    let mut intake = fixture.intake(granted);
    assert_eq!(fixture.submit(&mut intake, &frame("td")).1, Some(REFUSED));
    // Nor is a name when nothing is saved, or the saved name is malformed.
    for saved in [None, Some(&b"UPPER\n"[..])] {
        let _ = fs::remove_file(fixture.saved_path());
        if let Some(bytes) = saved {
            fixture.save(bytes);
        }
        let mut intake = fixture.intake(granted);
        assert_eq!(
            fixture.submit(&mut intake, &frame("my-laptop")).1,
            Some(REFUSED)
        );
    }
    // Refusals at the intake count nothing.
    assert_eq!(fixture.backoff().read().unwrap(), Entry::default());
}

#[test]
fn a_requester_the_table_does_not_grant_is_refused() {
    let fixture = Fixture::new("td");
    for table in [refused as fn() -> Result<Table, String>, missing] {
        let mut intake = fixture.intake(table);
        assert_eq!(
            fixture.submit(&mut intake, &frame("my-laptop")).1,
            Some(REFUSED)
        );
    }
    assert_eq!(fixture.backoff().read().unwrap(), Entry::default());
    let mut intake = fixture.intake(granted);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(ADMITTED)
    );
}

/// One queued request for the whole intake: a second requester is not
/// served while one waits, and none while one is under review.
#[test]
fn one_request_waits_at_a_time_and_the_state_says_so() {
    let fixture = Fixture::new("td");
    let (mut intake, _first) = queued(&fixture, "my-laptop");
    assert_eq!(intake.state(), [0x9f, 1, 0]);
    let (_second, answer) = fixture.submit(&mut intake, &frame("other"));
    assert_eq!(answer, None);
    let ready = intake.select().unwrap();
    assert_eq!(ready.name.name(), "my-laptop");
    assert_eq!(ready.requester(), fixture.uid());
    assert!(intake.selected_alive());
    assert_eq!(intake.state(), [0x9f, 0, 0]);
    assert!(intake.select().is_err());
    let (_third, answer) = fixture.submit(&mut intake, &frame("other"));
    assert_eq!(answer, None);
    intake.finish(false);
    assert!(!intake.selected_alive());
    assert_eq!(intake.state(), [0x9f, 0, 1]);
    fixture.lapse();
    let (_fourth, answer) = fixture.submit(&mut intake, &frame("other"));
    assert_eq!(answer, Some(ADMITTED));
    assert_eq!(intake.state(), [0x9f, 1, 1]);
}

/// Within the backoff a request is refused; past it, admitted. A backoff
/// root cannot read refuses the intake and the state says so.
#[test]
fn the_backoff_refuses_and_an_unreadable_one_refuses_the_intake() {
    let fixture = Fixture::new("td");
    let now = backoff::now();
    fixture.scratch.write(
        format!(
            "td-authd-backoff-v1\nhostname\t2\t{}\n",
            now.saturating_add(600)
        )
        .as_bytes(),
    );
    let mut intake = fixture.intake(granted);
    assert_eq!(intake.state(), [0x9f, 0, 2]);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(BACKING_OFF)
    );
    assert_eq!(intake.state(), [0x9f, 0, 2]);
    // The refusal changed nothing.
    assert_eq!(fixture.backoff().read().unwrap().count(), 2);
    fixture.scratch.write(
        format!(
            "td-authd-backoff-v1\nhostname\t2\t{}\n",
            now.saturating_sub(1)
        )
        .as_bytes(),
    );
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(ADMITTED)
    );
    // Counted at admission; the menu's count leaves it out while it waits.
    assert_eq!(fixture.backoff().read().unwrap().count(), 3);
    assert_eq!(intake.state(), [0x9f, 1, 2]);
    // Malformed: refused, and the state names it.
    let fixture = Fixture::new("td");
    fixture.scratch.write(b"td-authd-backoff-v1\nhostname\t2\n");
    let mut intake = fixture.intake(granted);
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(REFUSED)
    );
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    fixture.scratch.write(b"td-authd-backoff-v1\n");
    fs::set_permissions(fixture.scratch.file(), fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(REFUSED)
    );
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    // Repaired: `1f` reads it again, and the intake admits.
    fs::set_permissions(fixture.scratch.file(), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(intake.state(), [0x9f, 0, 0]);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(ADMITTED)
    );
}

/// Every admitted request counts at admission, its refusal running past
/// its 180-second life; one that ends unselected, by expiry or its
/// requester's departure, writes nothing more. A refusal counts nothing.
#[test]
fn an_admitted_request_counts_at_admission_however_it_ends() {
    let fixture = Fixture::new("td");
    let before = backoff::now();
    let (mut intake, client) = queued(&fixture, "my-laptop");
    let entry = fixture.backoff().read().unwrap();
    assert_eq!(entry.count(), 1);
    assert!(entry.refuses(before.saturating_add(209)));
    assert!(!entry.refuses(backoff::now().saturating_add(211)));
    intake.pending.as_mut().unwrap().deadline = Some(Instant::now());
    intake.tick();
    assert!(intake.pending.is_none());
    assert_eq!(fixture.backoff().read().unwrap(), entry);
    assert_eq!(intake.state(), [0x9f, 0, 1]);
    drop(client);
    // Departure.
    let fixture = Fixture::new("td");
    let (mut intake, client) = queued(&fixture, "my-laptop");
    // Only the departure may end the wait, not the request's expiry.
    intake.pending.as_mut().unwrap().deadline = None;
    drop(client);
    let until = Instant::now() + WAIT;
    while intake.pending.is_some() {
        assert!(Instant::now() < until);
        intake.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fixture.backoff().read().unwrap().count(), 1);
    // A request refused before admission counts nothing.
    let fixture = Fixture::new("td");
    let mut intake = fixture.intake(granted);
    let (client, _) = fixture.submit(&mut intake, &frame("td"));
    drop(client);
    intake.tick();
    assert_eq!(fixture.backoff().read().unwrap(), Entry::default());
}

/// A selected request's description: tag 12, the saved name beside the
/// new one, its requester, a fresh key; the backoff, which counted it at
/// admission, is not written again.
#[test]
fn the_description_names_both_names_and_writes_nothing() {
    let fixture = Fixture::new("td");
    let (mut intake, _client) = queued_for_consent(&fixture, "my-laptop");
    let admitted = fixture.backoff().read().unwrap();
    let ready = intake.select().unwrap();
    let change = intake.describe(PRIMARY_UID, ready).unwrap();
    assert_eq!(fixture.backoff().read().unwrap(), admitted);
    assert_eq!(admitted.count(), 1);
    let Operation::SetHostname {
        requester,
        old,
        new,
    } = change.request().operation()
    else {
        panic!("not a hostname change");
    };
    assert_eq!((old.as_str(), new.as_str()), ("td", "my-laptop"));
    assert_eq!(*requester, PRIMARY_UID);
    assert_eq!(change.request().owner(), PRIMARY_UID);
}

fn drawn(fixture: &Fixture) -> Change {
    let places = fixture.places(granted);
    let ready = Ready {
        name: Setting::parse("my-laptop").unwrap(),
        requester: PRIMARY_UID,
    };
    Change::drawn(
        PRIMARY_UID,
        ready,
        Setting::parse("td").unwrap(),
        &places,
        [9; 32],
    )
    .unwrap()
}

/// Presentation, then one commit, which saves the new name canonically
/// and clears the backoff; a retry or replay is refused.
#[test]
fn the_commit_saves_the_new_name_once_and_clears_the_backoff() {
    let fixture = Fixture::new("td");
    fixture
        .backoff()
        .admitted(Entry::default(), backoff::now())
        .unwrap();
    let mut change = drawn(&fixture);
    let request = change.request().clone();
    assert!(request.awaits_approval());
    assert!(change.commit(&request).is_err());
    assert_eq!(fixture.saved(), b"td\n");
    let wrong = Request::new([8; 32], PRIMARY_UID, request.operation().clone()).unwrap();
    assert!(change.presented(&wrong).is_err());
    change.presented(&request).unwrap();
    assert!(change.presented(&request).is_err());
    assert!(matches!(change.poll().unwrap(), Event::Commit(_)));
    assert!(change.commit(&wrong).is_err());
    change.commit(&request).unwrap();
    assert!(change.commit(&request).is_err());
    assert!(matches!(change.poll().unwrap(), Event::Complete));
    assert_eq!(fixture.saved(), b"my-laptop\n");
    let metadata = fs::metadata(fixture.saved_path()).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o644);
    assert_eq!(metadata.uid(), fixture.uid());
    assert_eq!(fixture.backoff().read().unwrap(), Entry::default());
}

/// Escape, expiry, or a key other than Enter pressed first, which the
/// compositor sends as a cancellation, write nothing: the saved name
/// stays and the count written at admission remains.
#[test]
fn an_unapproved_change_writes_nothing() {
    let fixture = Fixture::new("td");
    fixture
        .backoff()
        .admitted(Entry::default(), backoff::now())
        .unwrap();
    let mut cancelled = drawn(&fixture);
    let request = cancelled.request().clone();
    cancelled.presented(&request).unwrap();
    cancelled.cancel().unwrap();
    assert!(cancelled.commit(&request).is_err());
    assert!(matches!(cancelled.poll().unwrap(), Event::Failed(_)));
    let mut expired = drawn(&fixture);
    expired.deadline = Instant::now();
    assert!(expired.presented(&expired.request().clone()).is_err());
    assert!(matches!(expired.poll().unwrap(), Event::Failed(_)));
    assert_eq!(fixture.saved(), b"td\n");
    assert_eq!(fixture.backoff().read().unwrap().count(), 1);
}

/// The saved name is read again at commit: one changed since it was shown
/// is not replaced.
#[test]
fn a_saved_name_changed_since_the_prompt_is_not_replaced() {
    let fixture = Fixture::new("td");
    let mut change = drawn(&fixture);
    let request = change.request().clone();
    change.presented(&request).unwrap();
    fixture.save(b"elsewhere\n");
    change.commit(&request).unwrap();
    assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
    assert_eq!(fixture.saved(), b"elsewhere\n");
    let fixture = Fixture::new("td");
    let mut change = drawn(&fixture);
    let request = change.request().clone();
    change.presented(&request).unwrap();
    fs::set_permissions(fixture.saved_path(), fs::Permissions::from_mode(0o666)).unwrap();
    change.commit(&request).unwrap();
    assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
    assert_eq!(fixture.saved(), b"td\n");
}

/// A request counts when it is admitted: a generation torn down while it
/// waits, before selection or expiry, leaves the next generation's intake
/// refusing and its count kept.
#[test]
fn a_teardown_before_selection_still_counts_the_request() {
    let fixture = Fixture::new("td");
    let (intake, client) = queued(&fixture, "my-laptop");
    drop(intake);
    drop(client);
    let mut next = fixture.intake(granted);
    assert_eq!(next.state(), [0x9f, 0, 1]);
    assert_eq!(
        fixture.submit(&mut next, &frame("my-laptop")).1,
        Some(BACKING_OFF)
    );
}

/// While the backoff cannot be written nothing is admitted and `1f` says
/// so, a request's end and a successful read in between included; the
/// first write that succeeds admits again.
#[test]
fn a_backoff_root_cannot_write_refuses_until_a_write_succeeds() {
    let fixture = Fixture::new("td");
    fixture.scratch.write(b"td-authd-backoff-v1\n");
    // A directory where the write's temporary goes: reads succeed, writes
    // fail.
    let blocker = fixture.scratch.path.join("authd").join("backoff.new");
    fs::create_dir(&blocker).unwrap();
    let mut intake = fixture.intake(granted);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(REFUSED)
    );
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    intake.finish(false);
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    // A frame refused before any write leaves the failure standing.
    assert_eq!(fixture.submit(&mut intake, &frame("td")).1, Some(REFUSED));
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(REFUSED)
    );
    assert_eq!(intake.state(), [0x9f, 2, 0]);
    fs::remove_dir(&blocker).unwrap();
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(ADMITTED)
    );
    assert_eq!(intake.state(), [0x9f, 1, 0]);
}

/// A clock set back leaves a deadline far ahead: the intake cuts it to the
/// longest one admission could cause, 180 seconds and then 960, and
/// writes that back, so the refusal ends.
#[test]
fn a_clock_set_back_refuses_no_longer_than_the_bound() {
    let fixture = Fixture::new("td");
    let now = backoff::now();
    fixture.scratch.write(
        format!(
            "td-authd-backoff-v1\nhostname\t2\t{}\n",
            now.saturating_add(100_000)
        )
        .as_bytes(),
    );
    let mut intake = fixture.intake(granted);
    assert_eq!(
        fixture.submit(&mut intake, &frame("my-laptop")).1,
        Some(BACKING_OFF)
    );
    let text = fs::read_to_string(fixture.scratch.file()).unwrap();
    let until: u64 = text
        .trim_end()
        .rsplit('\t')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(until <= backoff::now().saturating_add(180 + 960), "{text}");
    assert!(until >= now.saturating_add(180 + 960), "{text}");
    assert!(
        text.starts_with("td-authd-backoff-v1\nhostname\t2\t"),
        "{text}"
    );
}

#[test]
fn the_client_refuses_a_malformed_name_before_connecting() {
    for name in ["", "UPPER", "a b", &"a".repeat(64)] {
        assert!(request(name).is_err());
    }
    assert_eq!(Refusal::Nothing.answer(), [0x9e, 0]);
    assert_eq!(Refusal::Principal.answer(), [0x9e, 1]);
}

#[test]
fn time_settings_bind_exact_values_and_cancellation_never_starts_the_helper() {
    for setting in [
        "set 2026-10-30T06:11:04Z",
        "timezone America/Los_Angeles",
        "automatic off",
    ] {
        let fixture = Fixture::new("td");
        let (mut intake, _client) = queued_for_consent(&fixture, &format!("time {setting}"));
        let ready = intake.select().unwrap();
        assert_eq!(ready.operation(), elevation::Operation::ManageTime);
        let mut change = intake.describe(PRIMARY_UID, ready).unwrap();
        let request = change.request().clone();
        assert!(request.awaits_approval());
        assert_eq!(Request::decode(&request.encode()).unwrap(), request);
        assert_eq!(
            request.operation(),
            &Operation::ManageTime {
                requester: PRIMARY_UID,
                setting: setting.into()
            }
        );
        assert!(change.commit(&request).is_err());
        assert!(change.helper.is_none());
        change.presented(&request).unwrap();
        let wrong = Request::new(
            *request.nonce(),
            PRIMARY_UID,
            Operation::ManageTime {
                requester: PRIMARY_UID,
                setting: "automatic on".into(),
            },
        )
        .unwrap();
        assert!(change.commit(&wrong).is_err());
        assert!(change.helper.is_none());
        change.cancel().unwrap();
        assert!(change.commit(&request).is_err());
        assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
        assert!(change.helper.is_none());
        assert_eq!(fixture.saved(), b"td\n");
    }
}

#[test]
fn publisher_replacement_needs_its_own_grant_and_exact_presented_approval() {
    let fixture = Fixture::new("td");
    let fingerprint = "a".repeat(64);
    let value = format!("publisher {fingerprint}");
    assert_eq!(
        Setting::parse(&value).unwrap().operation(),
        elevation::Operation::ReplacePublisher
    );
    let mut refused_intake = fixture.intake(refused);
    assert_eq!(
        fixture.submit(&mut refused_intake, &frame(&value)).1,
        Some(4)
    );
    drop(refused_intake);
    let (mut intake, _client) = queued_for_consent(&fixture, &value);
    let ready = intake.select().unwrap();
    let mut change = intake.describe(PRIMARY_UID, ready).unwrap();
    let request = change.request().clone();
    assert!(request.awaits_approval());
    assert_eq!(Request::decode(&request.encode()).unwrap(), request);
    assert!(request.lines().contains(&fingerprint));
    assert!(request
        .lines()
        .contains(&"TRUSTS FUTURE RELEASES FROM THIS ROOT".into()));
    assert!(request
        .lines()
        .contains(&"RESETS SAVED UPDATE VERSION HISTORY".into()));
    assert!(change.commit(&request).is_err());
    change.presented(&request).unwrap();
    let changed = Request::new(
        *request.nonce(),
        PRIMARY_UID,
        Operation::ReplacePublisher {
            requester: PRIMARY_UID,
            fingerprint: "b".repeat(64),
        },
    )
    .unwrap();
    assert!(change.commit(&changed).is_err());
    assert!(change.helper.is_none());
    change.cancel().unwrap();
    assert!(change.commit(&request).is_err());
    assert!(change.helper.is_none());
    for bad in ["publisher ", "publisher ../root", "publisher AAAA"] {
        assert!(Setting::parse(bad).is_err());
    }
}

/// Each of td-admin's four update requests binds its own kind and reboot
/// choice under the distinct `admin-update` grant; nothing starts before
/// a presented, unchanged approval.
#[test]
fn admin_updates_need_their_own_grant_and_exact_presented_approval() {
    for (words, source, reboot) in [
        ("update", false, true),
        ("update --no-reboot", false, false),
        ("update-from-source", true, true),
        ("update-from-source --no-reboot", true, false),
    ] {
        let fixture = Fixture::new("td");
        let value = format!("admin-update {words}");
        assert_eq!(
            Setting::parse(&value).unwrap().operation(),
            elevation::Operation::AdminUpdate
        );
        let mut refused_intake = fixture.intake(refused);
        assert_eq!(
            fixture.submit(&mut refused_intake, &frame(&value)).1,
            Some(4)
        );
        drop(refused_intake);
        let (mut intake, _client) = queued_for_consent(&fixture, &value);
        let ready = intake.select().unwrap();
        let mut change = intake.describe(PRIMARY_UID, ready).unwrap();
        let request = change.request().clone();
        assert_eq!(
            request.operation(),
            &Operation::AdminUpdate {
                requester: PRIMARY_UID,
                source,
                reboot,
            }
        );
        assert!(request.awaits_approval());
        assert_eq!(Request::decode(&request.encode()).unwrap(), request);
        assert_eq!(
            crate::consent::admin_update_words(source, reboot).join(" "),
            words
        );
        assert!(change.commit(&request).is_err());
        change.presented(&request).unwrap();
        let changed = Request::new(
            *request.nonce(),
            PRIMARY_UID,
            Operation::AdminUpdate {
                requester: PRIMARY_UID,
                source: !source,
                reboot,
            },
        )
        .unwrap();
        assert!(change.commit(&changed).is_err());
        assert!(change.helper.is_none());
        change.cancel().unwrap();
        assert!(change.commit(&request).is_err());
        assert!(change.helper.is_none());
    }
    for bad in [
        "admin-update ",
        "admin-update update ",
        "admin-update update --no-reboot --no-reboot",
        "admin-update rollback",
        "admin-update status",
        "admin-update update --repo /tmp/repo",
        "admin-update update-from-source main",
    ] {
        assert!(Setting::parse(bad).is_err(), "{bad}");
    }
    let table = Table::parse(
        "td-elevation-v1\n1000\tdeploy-rollback\tset-hostname\tdeploy-publish\tmanage-time\tenroll-admin-key\tmanage-volumes\treplace-publisher\n",
    )
    .unwrap();
    assert!(!table.grants(1000, elevation::Operation::AdminUpdate));
}

#[test]
fn time_settings_have_a_distinct_principal_and_refuse_malformed_values() {
    assert_eq!(
        Setting::parse("laptop").unwrap().operation(),
        elevation::Operation::SetHostname
    );
    assert_eq!(
        Setting::parse("time automatic on").unwrap().operation(),
        elevation::Operation::ManageTime
    );
    for text in [
        "time set 2026-02-29T00:00:00Z",
        "time timezone ../UTC",
        "time automatic yes",
        "time automatic off\n",
    ] {
        assert!(Setting::parse(text).is_err());
    }
    let table = Table::parse("td-elevation-v1\n1000\tset-hostname\n").unwrap();
    assert!(!table.grants(1000, elevation::Operation::ManageTime));
}

#[test]
fn volume_changes_bind_exact_values_and_cancellation_never_starts_the_helper() {
    for setting in [
        "add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
        "add old-root 0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9 ext4 exec",
        // The longest change: a 16-byte name, a 75-byte frame payload.
        "add abcdefghijklmnop 0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9 btrfs data",
        "remove backup",
    ] {
        let fixture = Fixture::new("td");
        let (mut intake, _client) = queued_for_consent(&fixture, &format!("volume {setting}"));
        let ready = intake.select().unwrap();
        assert_eq!(ready.operation(), elevation::Operation::ManageVolumes);
        let mut change = intake.describe(PRIMARY_UID, ready).unwrap();
        let request = change.request().clone();
        assert!(request.awaits_approval());
        assert_eq!(Request::decode(&request.encode()).unwrap(), request);
        assert_eq!(
            request.operation(),
            &Operation::ManageVolumes {
                requester: PRIMARY_UID,
                setting: setting.into()
            }
        );
        let lines = request.lines();
        assert!(lines.iter().any(|line| line == "CHANGE EXTRA VOLUMES"));
        assert!(lines.iter().any(|line| line.starts_with("VOLUME: ")));
        assert!(change.commit(&request).is_err());
        assert!(change.helper.is_none());
        change.presented(&request).unwrap();
        let wrong = Request::new(
            *request.nonce(),
            PRIMARY_UID,
            Operation::ManageVolumes {
                requester: PRIMARY_UID,
                setting: "remove other".into(),
            },
        )
        .unwrap();
        assert!(change.commit(&wrong).is_err());
        assert!(change.helper.is_none());
        change.cancel().unwrap();
        assert!(change.commit(&request).is_err());
        assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
        assert!(change.helper.is_none());
        assert_eq!(fixture.saved(), b"td\n");
    }
}

#[test]
fn volume_changes_have_a_distinct_principal_and_refuse_malformed_values() {
    assert_eq!(
        Setting::parse("volume remove backup").unwrap().operation(),
        elevation::Operation::ManageVolumes
    );
    for text in [
        "volume add ../etc 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data",
        "volume add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 vfat data",
        "volume add backup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs suid",
        "volume remove backup\n",
        "volume remove",
    ] {
        assert!(Setting::parse(text).is_err(), "{text:?}");
    }
    let table = Table::parse("td-elevation-v1\n1000\tmanage-time\n").unwrap();
    assert!(!table.grants(1000, elevation::Operation::ManageVolumes));
    // A request naming another owner or a malformed change never forms.
    assert!(Request::new(
        [1; 32],
        1000,
        Operation::ManageVolumes {
            requester: 1001,
            setting: "remove backup".into(),
        },
    )
    .is_err());
    assert!(Request::new(
        [1; 32],
        1000,
        Operation::ManageVolumes {
            requester: 1000,
            setting: "remove Backup".into(),
        },
    )
    .is_err());
}

/// The description of a disk write is root's record of it and nothing the
/// requester says: without that record, or with one that is not root's own
/// or names another write, there is nothing to approve.
#[test]
fn a_disk_write_is_described_by_roots_record_alone() {
    let id = "a5".repeat(16);
    let record = format!("{id} sdc 17 31042043904 x{} - vfat CAMERA\n", "1b5b324a");
    let tree = crate::test_temp::TempDir::new("disk-write").unwrap();
    let path = tree.path().join(format!("write-{id}"));
    let describe = || {
        let fixture = Fixture::new("td");
        let (mut intake, client) = queued_for_consent(&fixture, &format!("disk-write {id}"));
        intake.places.writes = Box::leak(tree.path().to_path_buf().into_boxed_path());
        let ready = intake.select().unwrap();
        assert_eq!(ready.operation(), elevation::Operation::ReplaceMedia);
        let change = intake.describe(PRIMARY_UID, ready);
        drop(client);
        (fixture, change)
    };
    let refused = || describe().1.err().unwrap();
    let mode = |mode| fs::set_permissions(tree.path(), fs::Permissions::from_mode(mode)).unwrap();
    mode(0o700);
    assert_eq!(refused(), "no such disk write waits");
    fs::write(&path, &record).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(refused(), "the disk write's record is not root's");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let other = record.replacen("a5", "b5", 1);
    for wrong in ["", &other, record.trim_end(), &"x".repeat(5000)] {
        fs::write(&path, wrong).unwrap();
        assert_eq!(refused(), "malformed disk write record");
    }
    let elsewhere = tree.path().join("elsewhere");
    fs::write(&elsewhere, &record).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    assert_eq!(refused(), "no such disk write waits");
    fs::remove_file(&path).unwrap();
    fs::write(&path, &record).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    // Where others can enter, the right record is not taken either.
    for open in [0o755, 0o711, 0o770, 0o1700] {
        mode(open);
        assert_eq!(
            refused(),
            "the disk writes' directory is not root's alone",
            "{open:o}"
        );
    }
    mode(0o700);

    let (_fixture, change) = describe();
    let mut change = change.unwrap();
    let request = change.request().clone();
    assert!(request.awaits_approval());
    assert_eq!(Request::decode(&request.encode()).unwrap(), request);
    assert_eq!(
        request.operation(),
        &Operation::WriteMedia {
            requester: PRIMARY_UID,
            id: [0xa5; 16],
            disk: "sdc".into(),
            sequence: 17,
            bytes: 31_042_043_904,
            model: Some(Label::model(b"\x1b[2J")),
            serial: None,
            holds: "vfat CAMERA".into(),
        }
    );
    // Nothing runs before the person's Enter on the presented prompt, nor
    // after a no.
    assert!(change.commit(&request).is_err());
    change.presented(&request).unwrap();
    change.cancel().unwrap();
    assert!(change.commit(&request).is_err());
    assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
    assert!(change.helper.is_none());
}

#[test]
fn disk_writes_have_a_distinct_principal_and_name_one_id() {
    let id = "a5".repeat(16);
    assert_eq!(
        Setting::parse(&format!("disk-write {id}"))
            .unwrap()
            .operation(),
        elevation::Operation::ReplaceMedia
    );
    for text in [
        "disk-write ".to_string(),
        "disk-write sdc".into(),
        format!("disk-write {id}\n"),
        format!("disk-write {}", id.to_uppercase()),
        format!("disk-write x/{id}"),
    ] {
        assert!(Setting::parse(&text).is_err(), "{text:?}");
    }
    let table = Table::parse("td-elevation-v1\n1000\tmanage-volumes\n").unwrap();
    assert!(!table.grants(1000, elevation::Operation::ReplaceMedia));
}

#[test]
fn a_signal_frame_requires_a_pinned_review_and_one_trusted_consent() {
    let tree = crate::test_temp::TempDir::new("signal-intake").unwrap();
    let dir = tree.path().join("20");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("status"),
        b"Uid: 98304 98304 98304 98304\nNStgid: 20 2\nPPid: 10\n",
    )
    .unwrap();
    fs::write(dir.join("cgroup"), b"0::/td-workload-98304/session\n").unwrap();
    let body = format!("SIGSTOP selected 20 20.{}", dir.metadata().unwrap().ino());
    let body = format!("{body}{:2112}", "");
    for (limit, expire) in [
        (0, false),
        (1, false),
        (2, false),
        (3, false),
        (4, false),
        (5, false),
        (6, false),
        (6, true),
    ] {
        let fixture = Fixture::new("td");
        let mut intake = fixture.intake(granted);
        let mut client = UnixStream::connect(fixture.scratch.path.join("intake")).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (stream, _) = intake.listener.accept().unwrap();
        let pending = Pending::new(crate::allocation::Alloc::new(limit), stream, intake.owner);
        if limit == 0 {
            assert_eq!(pending.err().unwrap().kind(), io::ErrorKind::OutOfMemory);
            assert_eq!(intake.state(), [0x9f, 0, 0]);
            continue;
        }
        intake.pending = Some(pending.unwrap());
        intake.tick();
        let mut greeting = [0; 8];
        client.read_exact(&mut greeting).unwrap();
        assert_eq!(&greeting, GREETING);
        client.write_all(&[255]).unwrap();
        client
            .write_all(&(body.len() as u16).to_be_bytes())
            .unwrap();
        client.write_all(&body.as_bytes()[..8]).unwrap();
        let prepare =
            |admission: &crate::allocation::Alloc, body: &[u8], stream: &UnixStream, pid| {
                crate::process_signals::Plan::prepare_in(
                    admission,
                    body,
                    stream,
                    pid,
                    tree.path().to_str().unwrap(),
                    || {
                        crate::workload_accounts::Ledger::parse(
                            "td-accounts-v1\nsandbox\tdemo\t98304\n",
                        )
                    },
                )
            };
        intake.tick_with(prepare);
        if limit == 1 {
            assert!(intake.pending.is_none());
            assert_eq!(intake.state(), [0x9f, 0, 0]);
            continue;
        }
        assert!(intake.pending.as_ref().unwrap().name.is_none());
        client.write_all(&body.as_bytes()[8..]).unwrap();
        for _ in 0..8 {
            intake.tick_with(prepare);
        }
        if limit < 5 {
            assert!(intake.pending.is_none());
            assert_eq!(intake.state(), [0x9f, 0, 0]);
            continue;
        }
        let mut reply = [0];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply, [ADMITTED]);
        set_consent_requester(&mut intake, PRIMARY_UID);
        let ready = intake.select();
        if limit == 5 {
            assert_eq!(ready.err().as_deref(), Some(""));
            assert!(!intake.in_flight);
            assert_eq!(intake.state(), [0x9f, 1, 0]);
            let pending = intake.pending.as_ref().unwrap();
            assert!(!pending.selected && pending.signal.is_some());
            continue;
        }
        let ready = ready.unwrap();
        assert_eq!(ready.operation(), elevation::Operation::SignalProcesses);
        let mut change = intake.describe(PRIMARY_UID, ready).unwrap();
        let request = change.request().clone();
        assert!(change.commit(&request).is_err());
        assert!(matches!(change.poll().unwrap(), Event::Present(_)));
        let other = Request::new([8; 32], PRIMARY_UID, request.operation().clone()).unwrap();
        assert!(change.presented(&other).is_err());
        change.presented(&request).unwrap();
        assert!(matches!(change.poll().unwrap(), Event::Commit(_)));
        if expire {
            change.commit(&request).unwrap();
            change.helper = Some(crate::inspection::tests::fixture(0));
            change.signal.as_mut().unwrap().expire();
            assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
            assert!(change.helper.is_none());
        } else {
            change.cancel().unwrap();
            assert!(change.commit(&request).is_err());
        }
        assert!(matches!(change.poll().unwrap(), Event::Failed(_)));
        intake.finish(false);
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply, [0]);
    }
}

#[test]
fn hostname_frames_spend_the_request_allowance_before_admission() {
    for limit in 1..=3 {
        let fixture = Fixture::new("td");
        let mut intake = fixture.intake(granted);
        let mut client = UnixStream::connect(fixture.scratch.path.join("intake")).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (stream, _) = intake.listener.accept().unwrap();
        intake.pending =
            Some(Pending::new(crate::allocation::Alloc::new(limit), stream, intake.owner).unwrap());
        intake.tick();
        let mut hello = [0; 8];
        client.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, GREETING);
        client.write_all(&frame("notebook")).unwrap();
        for _ in 0..8 {
            intake.tick();
        }
        if limit == 1 {
            assert!(intake.pending.is_none());
            assert_eq!(intake.state(), [0x9f, 0, 0]);
        } else {
            let mut reply = [0];
            client.read_exact(&mut reply).unwrap();
            assert_eq!(reply, [ADMITTED]);
            let selection = intake.select();
            if limit == 2 {
                assert_eq!(selection.err().as_deref(), Some(""));
                assert!(!intake.in_flight);
            } else {
                assert_eq!(selection.unwrap().name.name(), "notebook");
            }
        }
    }
}

/// Every kind of request shares this client, but only a hostname waits for a
/// restart.
#[test]
fn only_a_hostname_change_says_that_it_requires_a_restart() {
    let key = "0".repeat(64);
    let publisher = format!("publisher {key}");
    for (request, consequence) in [
        ("notebook", " Hostname changes require a restart."),
        (
            "admin-update update",
            " The admin service started that job.",
        ),
        ("time automatic on", ""),
        (publisher.as_str(), ""),
    ] {
        let setting = Setting::parse(request).unwrap();
        assert_eq!(setting.consequence(), consequence, "{request}");
    }
}
