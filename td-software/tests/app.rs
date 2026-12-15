//! The window's state driven as a person would, the compositor's answers
//! written by the test.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use td_software::app::{Action, App, Standing, POLL_ACTIVE_MS, POLL_IDLE_MS};
use td_software::registry::{self, Application};
use td_software::snapshot::{
    self, Admitted, CacheStatus, DeployStatus, GenerationStatus, Progress, Stage, Status,
};
use td_software::worker::{self, Failure, Job, Reply};
use td_ui::raster::{Scale, Surface};
use td_ui::window::{Input, PointerPhase};

const COMMIT: &str = "7985364b35b83cfe5aa17a00932df1c2d1dae69e5c592aa637a53ff1d53fdabc";
const RUNTIME_COMMIT: &str = "bd44a62300000000000000000000000000000000000000000000000000000000";
const REGISTRY: &str = "mail\t/td/store/x-mail/app.spec\nfirefox\t/td/store/x-firefox/app.spec\n";
const LAUNCHER: &str =
    "firefox\tFirefox\tweb browser\torg.mozilla.firefox\nmail\tMail\temail\ttd-mail\n";

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn applications() -> Vec<Application> {
    registry::applications(&UNLIMITED, REGISTRY, Some(LAUNCHER)).unwrap()
}

fn app() -> App {
    let surface = Surface::new(1024, 768, Scale::default()).unwrap();
    App::new(applications(), None, surface)
}

fn generation(serves: bool) -> GenerationStatus {
    GenerationStatus {
        generation: 1,
        serves,
        application: DeployStatus {
            row: Admitted {
                exact_ref: "app/org.mozilla.firefox/x86_64/stable".into(),
                commit: COMMIT.into(),
                timestamp: 1_760_000_000,
            },
            bytes: Some(301_000_000),
        },
        runtime: DeployStatus {
            row: Admitted {
                exact_ref: "runtime/org.freedesktop.Platform/x86_64/25.08".into(),
                commit: RUNTIME_COMMIT.into(),
                timestamp: 1_759_000_000,
            },
            bytes: None,
        },
    }
}

fn firefox(current: Option<GenerationStatus>, progress: Option<Progress>) -> String {
    Status {
        name: "firefox".into(),
        cache: Some(CacheStatus {
            current,
            previous: None,
            checked: Some(1_760_000_100),
            refused: None,
            progress,
        }),
    }
    .render()
}

/// What the compositor answers to a status, as td-compositor writes it.
fn answer(operation: &str, last: &str, state: &str, record: &str) -> String {
    format!("ok\noperation={operation}\nlast={last}\nrecord={state}\n{record}")
}

fn status(app: &mut App, name: &str, text: &str) {
    let reply = worker::reply(Job::Status(name.into()), Ok(text.into()));
    app.reply(reply);
}

fn key(app: &mut App, chord: &str) {
    app.input(Input::Key {
        chord,
        repeat: false,
    });
}

/// The app's first asks, answered: mail built in, firefox not installed.
fn opened() -> App {
    let mut app = app();
    app.tick(0);
    let jobs = app.take_jobs();
    // Mail is built in: there is no cache to ask about.
    assert_eq!(jobs, [Job::Status("firefox".into())]);
    status(
        &mut app,
        "firefox",
        &answer("none", "none", "current", &firefox(None, None)),
    );
    app
}

#[test]
fn the_registry_lists_flathub_first_by_display_name() {
    let list = applications();
    let mut built = false;
    for attempts in 0..32 {
        let admission = td_alloc::Alloc::new(attempts);
        let actual = registry::applications(&admission, REGISTRY, Some(LAUNCHER));
        if let Ok(catalog) = actual {
            assert!(attempts > 0);
            assert_eq!(catalog, list);
            built = true;
            break;
        }
        assert_eq!(actual.unwrap_err(), "");
    }
    assert!(built);
    let names: Vec<_> = list
        .iter()
        .map(|a| (a.name.as_str(), a.display.as_str()))
        .collect();
    assert_eq!(names, [("firefox", "Firefox"), ("mail", "Mail")]);
    assert_eq!(
        list[0].flathub,
        Some("app/org.mozilla.firefox/x86_64/stable")
    );
    assert_eq!(list[1].flathub, None);
    // Without the launcher table, the names stand.
    let bare = registry::applications(&UNLIMITED, REGISTRY, None).unwrap();
    assert_eq!(bare[0].display, "firefox");
    // A display name with a control character is not shown.
    let odd = registry::applications(&UNLIMITED, REGISTRY, Some("mail\tM\u{7}ail\tx\n")).unwrap();
    assert_eq!(odd[1].display, "mail");
    for bad in [
        "Firefox\t/x\n",
        "firefox\n",
        "\t/x\n",
        "firefox\t/x\nfirefox\t/y\n",
        "1app\t/x\n",
    ] {
        assert!(
            registry::applications(&UNLIMITED, bad, None).is_err(),
            "{bad:?}"
        );
    }
    let huge = "a\t/x\n".repeat(registry::MAX_TABLE_BYTES);
    assert!(registry::applications(&UNLIMITED, &huge, None).is_err());
    assert!(registry::valid_name("org.example_app-2"));
    assert!(!registry::valid_name(&"a".repeat(65)));
}

#[test]
fn answers_parse_strictly() {
    assert_eq!(snapshot::answer("ok\nbody\n"), Ok("body\n"));
    assert_eq!(
        snapshot::answer("error firefox has no launcher entry\n"),
        Err(Failure {
            reason: "firefox has no launcher entry".into(),
            definite: true,
        })
    );
    assert_eq!(
        snapshot::answer("unavailable the program authority did not answer in time\n"),
        Err(Failure {
            reason: "the program authority did not answer in time".into(),
            definite: false,
        })
    );
    assert!(snapshot::answer("ok").is_err());
    assert!(snapshot::answer("maybe\n").is_err());
    let record = firefox(None, None);
    let parsed = snapshot::parse("firefox", &answer("install", "none", "older", &record)[3..]);
    let parsed = parsed.unwrap();
    assert_eq!(parsed.operation, Some(snapshot::Operation::Install));
    assert!(matches!(parsed.record, snapshot::Record::Older(_)));
    let failed = snapshot::parse(
        "firefox",
        "operation=none\nlast=remove\tfailed\tfirefox is running\nrecord=failed\n",
    )
    .unwrap();
    assert_eq!(
        failed.last,
        Some((
            snapshot::Operation::Remove,
            Some("firefox is running".into())
        ))
    );
    for bad in [
        "operation=none\nlast=none\nrecord=unread\nextra",
        "operation=launch\nlast=none\nrecord=unread\n",
        "operation=none\nlast=install\tmaybe\nrecord=unread\n",
        "operation=none\nlast=install\tfailed\t\nrecord=unread\n",
        "operation=none\nlast=none\nrecord=current\n",
        "last=none\noperation=none\nrecord=unread\n",
    ] {
        assert!(snapshot::parse("firefox", bad).is_err(), "{bad:?}");
    }
    // The record must be the asked application's.
    let mail = Status {
        name: "mail".into(),
        cache: None,
    }
    .render();
    let other = format!("operation=none\nlast=none\nrecord=current\n{mail}");
    assert!(snapshot::parse("firefox", &other).is_err());
}

#[test]
fn a_built_in_application_offers_nothing_and_a_flathub_one_install() {
    let mut app = opened();
    assert_eq!(app.names(), ["firefox", "mail"]);
    assert_eq!(app.metas(), ["not installed", "built in"]);
    assert_eq!(app.selected(), Some("firefox"));
    assert_eq!(app.standing(), Some(Standing::NotInstalled));
    assert_eq!(
        app.actions(),
        [(Action::Install, true), (Action::DeleteData, true)]
    );
    key(&mut app, "Down");
    assert_eq!(app.selected(), Some("mail"));
    assert_eq!(app.standing(), Some(Standing::BuiltIn));
    assert!(app.actions().is_empty());
    key(&mut app, "i");
    key(&mut app, "x");
    assert!(app.take_jobs().is_empty());
    assert!(!app.dialog_open());
    let details = app.details();
    assert!(details.iter().any(|(line, _)| line.starts_with("Built in")));
}

#[test]
fn install_runs_through_root_and_reports_its_end() {
    let mut app = opened();
    app.tick(1);
    assert!(app.take_jobs().is_empty(), "nothing is due yet");
    key(&mut app, "Return");
    assert_eq!(
        app.take_jobs(),
        [Job::Operation(
            snapshot::Operation::Install,
            "firefox".into()
        )]
    );
    // Asked: the buttons are off and the list says so before root answers.
    assert_eq!(app.metas()[0], "installing");
    assert_eq!(
        app.actions(),
        [(Action::Install, false), (Action::DeleteData, false)]
    );
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Ok(()),
    ));
    app.tick(2);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
    let progress = Progress {
        stage: Stage::Fetch,
        part: Some(snapshot::Part::Application),
        objects: 1200,
        objects_known: 4000,
        objects_bound: 1_000_000,
        bytes: 52_000_000,
        bytes_bound: 4_000_000_000,
    };
    status(
        &mut app,
        "firefox",
        &answer("install", "none", "current", &firefox(None, Some(progress))),
    );
    assert_eq!(app.metas()[0], "installing");
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(
        details.contains(&"Working: Fetching the application.".to_string()),
        "{details:?}"
    );
    assert!(
        details.iter().any(|line| line
            .starts_with("52.0 MB downloaded; 1,200 of 4,000 objects found so far completed.")),
        "{details:?}"
    );
    // A busy entry is asked again within the second.
    app.tick(2 + POLL_ACTIVE_MS - 1);
    assert!(app.take_jobs().is_empty());
    app.tick(2 + POLL_ACTIVE_MS);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "install\tok",
            "current",
            &firefox(Some(generation(true)), None),
        ),
    );
    assert_eq!(app.message(), "Firefox is installed");
    assert_eq!(app.standing(), Some(Standing::Installed { stale: false }));
    assert_eq!(
        app.actions(),
        [
            (Action::Launch, true),
            (Action::Update, true),
            (Action::Remove, true)
        ]
    );
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(
        details.contains(
            &"Size on disk: 301.0 MB for the application, unmeasured for its runtime".to_string()
        ),
        "{details:?}"
    );
    assert!(details
        .iter()
        .any(|line| line.starts_with("Version: application commit 7985364b35b8 of 2025-10-09")));
    // Idle now: asked again only after the idle interval.
    let now = 2 + POLL_ACTIVE_MS;
    app.tick(now + POLL_IDLE_MS - 1);
    assert!(app.take_jobs().is_empty());
    app.tick(now + POLL_IDLE_MS);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
    key(&mut app, "Return");
    assert_eq!(app.take_jobs(), [Job::Launch("firefox".into())]);
}

#[test]
fn a_refused_start_or_a_failed_operation_says_why() {
    let mut app = opened();
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Err(Failure {
            reason: "an operation on firefox is already running".into(),
            definite: true,
        }),
    ));
    assert_eq!(
        app.message(),
        "Root did not start the install: an operation on firefox is already running"
    );
    assert_eq!(app.actions()[0], (Action::Install, true));
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Ok(()),
    ));
    // It ended before the next status was read.
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "install\tfailed\tFlathub's summary signature does not verify",
            "current",
            &firefox(None, None),
        ),
    );
    assert_eq!(
        app.message(),
        "The install of Firefox failed: Flathub's summary signature does not verify"
    );
    assert_eq!(app.actions()[0], (Action::Install, true));
}

fn installed() -> App {
    let mut app = opened();
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "none",
            "current",
            &firefox(Some(generation(true)), None),
        ),
    );
    app
}

#[test]
fn remove_asks_first_and_escape_keeps_it() {
    let mut app = installed();
    key(&mut app, "x");
    assert!(app.dialog_open());
    let problems = td_ui::keys::check(&app.key_list());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
    assert!(text.contains("Remove Firefox?"), "{text}");
    // Cancel starts focused: Return keeps it.
    key(&mut app, "Return");
    assert!(!app.dialog_open());
    assert!(app.take_jobs().is_empty());
    assert_eq!(app.message(), "Nothing changed");
    key(&mut app, "x");
    key(&mut app, "Escape");
    assert!(!app.dialog_open());
    assert!(app.take_jobs().is_empty());
}

#[test]
fn remove_confirmed_asks_root_and_a_change_makes_the_question_stale() {
    // How many Tabs from where the question opens reach the button that
    // confirms: Return there asks root.
    let mut app = installed();
    key(&mut app, "x");
    let mut tabs = 0;
    loop {
        let mut trial = installed();
        key(&mut trial, "x");
        for _ in 0..tabs {
            key(&mut trial, "Tab");
        }
        key(&mut trial, "Return");
        let jobs = trial.take_jobs();
        if !jobs.is_empty() {
            assert_eq!(
                jobs,
                [Job::Operation(
                    snapshot::Operation::Remove,
                    "firefox".into()
                )]
            );
            break;
        }
        tabs += 1;
        assert!(tabs < 4, "no focus confirms");
    }
    for _ in 0..tabs {
        key(&mut app, "Tab");
    }
    // The status changes under the question: it closes at once,
    // unanswered.
    status(
        &mut app,
        "firefox",
        &answer(
            "update",
            "none",
            "current",
            &firefox(Some(generation(true)), None),
        ),
    );
    assert!(!app.dialog_open());
    assert!(app.take_jobs().is_empty());
    assert_eq!(app.message(), "The application changed; ask again");
}

#[test]
fn delete_data_is_offered_only_without_an_installed_version() {
    let mut app = installed();
    key(&mut app, "D");
    assert!(!app.dialog_open());
    let mut app = opened();
    key(&mut app, "D");
    assert!(app.dialog_open());
    let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
    assert!(text.contains("Delete Firefox's data?"), "{text}");
    assert!(text.contains("cannot be undone"), "{text}");
}

#[test]
fn a_stale_installation_says_so() {
    let mut app = opened();
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "none",
            "current",
            &firefox(Some(generation(false)), None),
        ),
    );
    assert_eq!(app.standing(), Some(Standing::Installed { stale: true }));
    assert_eq!(app.metas()[0], "needs checking");
}

#[test]
fn an_unreachable_compositor_is_reported_and_retried() {
    let mut app = app();
    app.tick(0);
    for job in app.take_jobs() {
        app.reply(worker::run(None, job));
    }
    assert_eq!(app.metas(), ["unreachable", "built in"]);
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(details[1].starts_with("Its status cannot be read: no compositor control socket"));
    app.tick(1);
    assert!(app.take_jobs().is_empty());
    app.tick(td_software::app::POLL_RETRY_MS);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
}

#[test]
fn buttons_answer_a_press_and_release_on_them() {
    let mut app = opened();
    // Find the Install button by pressing and releasing across the lower
    // left of the window.
    let mut found = None;
    'scan: for y in (0..768).rev().step_by(4) {
        for x in (0..400).step_by(4) {
            let mut trial = opened();
            trial.input(Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                extend: false,
                follow: false,
            });
            trial.input(Input::Pointer {
                phase: PointerPhase::Release,
                x,
                y,
                extend: false,
                follow: false,
            });
            let jobs = trial.take_jobs();
            if !jobs.is_empty() {
                assert_eq!(
                    jobs,
                    [Job::Operation(
                        snapshot::Operation::Install,
                        "firefox".into()
                    )]
                );
                found = Some((x, y));
                break 'scan;
            }
        }
    }
    let (x, y) = found.expect("an Install button");
    app.input(Input::Pointer {
        phase: PointerPhase::Press,
        x,
        y,
        extend: false,
        follow: false,
    });
    // Released elsewhere: nothing.
    app.input(Input::Pointer {
        phase: PointerPhase::Release,
        x: 900,
        y: 10,
        extend: false,
        follow: false,
    });
    assert!(app.take_jobs().is_empty());
}

#[test]
fn the_keys_are_spelled_as_the_keymap_spells_them() {
    let app = opened();
    let problems = td_ui::keys::check(&app.key_list());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
    assert!(text.contains("Firefox"), "{text}");
    assert!(text.contains("not installed"), "{text}");
    assert!(text.contains("F1: keys"), "{text}");
}

#[test]
fn sizes_and_counts_read_as_a_person_reads_them() {
    use td_software::app::{count, size};
    assert_eq!(size(999).to_string(), "999 bytes");
    assert_eq!(size(1000).to_string(), "1.0 kB");
    assert_eq!(size(52_000_000).to_string(), "52.0 MB");
    assert_eq!(size(u64::MAX).to_string(), "18446744.1 TB");
    assert_eq!(count(0).to_string(), "0");
    assert_eq!(count(1234567).to_string(), "1,234,567");
    assert_eq!(count(100).to_string(), "100");
}

#[test]
fn a_status_that_fails_later_is_shown_and_the_operation_stays_pending() {
    let mut app = opened();
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Ok(()),
    ));
    app.reply(Reply::Status(
        "firefox".into(),
        Box::new(Err("cannot reach the compositor: gone".into())),
    ));
    assert_eq!(app.metas()[0], "unreachable");
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(
        details
            .iter()
            .any(|line| line.starts_with("Its status cannot be read now")
                && line.ends_with("cannot reach the compositor: gone")),
        "{details:?}"
    );
    // Still pending: nothing can be started twice meanwhile.
    assert_eq!(app.actions()[0], (Action::Install, false));
}

#[test]
fn an_unanswered_start_is_settled_by_the_next_status() {
    let unavailable = || Failure {
        reason: "the program authority did not answer in time".into(),
        definite: false,
    };
    // It had started and ended: reported as ended.
    let mut app = opened();
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Err(unavailable()),
    ));
    assert!(app
        .message()
        .starts_with("The install of Firefox may not have started"));
    assert_eq!(app.actions()[0], (Action::Install, false));
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "install\tok",
            "current",
            &firefox(Some(generation(true)), None),
        ),
    );
    assert_eq!(app.message(), "Firefox is installed");
    // It never reached root: said so, and Install is offered again.
    let mut app = opened();
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Err(unavailable()),
    ));
    status(
        &mut app,
        "firefox",
        &answer("none", "none", "current", &firefox(None, None)),
    );
    assert_eq!(app.message(), "The install of Firefox did not start");
    assert_eq!(app.actions()[0], (Action::Install, true));
}

#[test]
fn a_press_arms_an_action_not_a_place() {
    let mut app = opened();
    let (x, y) = install_button(&app);
    app.input(Input::Pointer {
        phase: PointerPhase::Press,
        x,
        y,
        extend: false,
        follow: false,
    });
    // Installed by another path between press and release: Launch now
    // sits where Install was, and the release starts nothing.
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "none",
            "current",
            &firefox(Some(generation(true)), None),
        ),
    );
    app.input(Input::Pointer {
        phase: PointerPhase::Release,
        x,
        y,
        extend: false,
        follow: false,
    });
    assert!(app.take_jobs().is_empty());
}

#[test]
fn a_narrow_window_keeps_every_button_above_the_status_row() {
    let surface = Surface::new(200, 160, Scale::default()).unwrap();
    let mut app = installed();
    app.input(Input::Resize(surface));
    let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
    for label in ["Launch", "Check now", "Remove"] {
        assert!(text.contains(label), "{label}:\n{text}");
    }
    // A press on the status row opens the keys and arms nothing.
    for x in (0..200).step_by(4) {
        app.input(Input::Pointer {
            phase: PointerPhase::Press,
            x,
            y: 155,
            extend: false,
            follow: false,
        });
        app.input(Input::Pointer {
            phase: PointerPhase::Release,
            x,
            y: 155,
            extend: false,
            follow: false,
        });
    }
    assert!(app.take_jobs().is_empty());
    assert!(!app.dialog_open());
    assert!(app.take_show_keys());
}

#[test]
fn delete_data_is_not_offered_for_an_application_never_checked() {
    let mut app = opened();
    let never = Status {
        name: "firefox".into(),
        cache: Some(CacheStatus {
            current: None,
            previous: None,
            checked: None,
            refused: None,
            progress: None,
        }),
    }
    .render();
    status(
        &mut app,
        "firefox",
        &answer("none", "none", "current", &never),
    );
    assert_eq!(app.actions(), [(Action::Install, true)]);
}

#[test]
fn a_record_older_than_the_last_operation_holds_the_buttons() {
    let mut app = installed();
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "remove\tok",
            "older",
            &firefox(Some(generation(true)), None),
        ),
    );
    assert_eq!(
        app.actions(),
        [
            (Action::Launch, true),
            (Action::Update, false),
            (Action::Remove, false)
        ]
    );
}

#[test]
fn one_launch_at_a_time() {
    let mut app = installed();
    key(&mut app, "l");
    key(&mut app, "l");
    assert_eq!(app.take_jobs(), [Job::Launch("firefox".into())]);
    app.reply(Reply::Launch("firefox".into(), Ok(())));
    key(&mut app, "l");
    assert_eq!(app.take_jobs(), [Job::Launch("firefox".into())]);
}

#[test]
fn f5_asks_again_even_with_a_status_out() {
    let mut app = opened();
    app.tick(POLL_IDLE_MS);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
    // A status is out: F5 asks nothing twice, but the next comes at once
    // when it lands.
    key(&mut app, "F5");
    assert!(app.take_jobs().is_empty());
    status(
        &mut app,
        "firefox",
        &answer("none", "none", "current", &firefox(None, None)),
    );
    app.tick(POLL_IDLE_MS);
    assert_eq!(app.take_jobs(), [Job::Status("firefox".into())]);
}

/// Where Install is: found by pressing across the window's lower left.
fn install_button(_app: &App) -> (i64, i64) {
    for y in (0..768).rev().step_by(4) {
        for x in (0..400).step_by(4) {
            let mut trial = opened();
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                trial.input(Input::Pointer {
                    phase,
                    x,
                    y,
                    extend: false,
                    follow: false,
                });
            }
            if !trial.take_jobs().is_empty() {
                return (x, y);
            }
        }
    }
    panic!("no Install button");
}

#[test]
fn a_failed_read_keeps_the_last_record_and_its_actions() {
    let mut app = installed();
    status(&mut app, "firefox", &answer("none", "none", "failed", ""));
    assert_eq!(app.standing(), Some(Standing::Installed { stale: false }));
    assert_eq!(
        app.actions(),
        [
            (Action::Launch, true),
            (Action::Update, true),
            (Action::Remove, true)
        ]
    );
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(details.contains(&"Root could not read its status this time.".to_string()));
}

#[test]
fn a_failed_read_shows_no_old_progress_and_leaves_actions_on() {
    let mut app = opened();
    let progress = Progress {
        stage: Stage::Fetch,
        part: Some(snapshot::Part::Application),
        objects: 1,
        objects_known: 2,
        objects_bound: 10,
        bytes: 3,
        bytes_bound: 40,
    };
    status(
        &mut app,
        "firefox",
        &answer("none", "none", "current", &firefox(None, Some(progress))),
    );
    assert_eq!(
        app.actions(),
        [(Action::Install, false), (Action::DeleteData, false)]
    );
    // A writer killed mid-download can leave a cache td-app cannot
    // read; what clears it must not wait on that writer.
    status(&mut app, "firefox", &answer("none", "none", "failed", ""));
    assert_eq!(app.metas()[0], "not installed");
    assert_eq!(
        app.actions(),
        [(Action::Install, true), (Action::DeleteData, true)]
    );
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(
        !details.iter().any(|line| line.starts_with("Working:")),
        "{details:?}"
    );
}

#[test]
fn a_cache_root_never_could_read_offers_remove() {
    let mut app = app();
    app.tick(0);
    app.take_jobs();
    status(&mut app, "firefox", &answer("none", "none", "failed", ""));
    assert_eq!(app.standing(), Some(Standing::Unknown));
    assert_eq!(app.metas()[0], "unreadable");
    assert_eq!(app.actions(), [(Action::Remove, true)]);
    key(&mut app, "x");
    assert!(app.dialog_open());
}

#[test]
fn asking_says_what_in_words() {
    let mut app = installed();
    key(&mut app, "c");
    assert_eq!(
        app.message(),
        "Asking root to check for an update to Firefox"
    );
}

#[test]
fn an_uncertain_start_is_not_credited_with_an_earlier_outcome() {
    let mut app = opened();
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "install\tfailed\tno route",
            "current",
            &firefox(None, None),
        ),
    );
    key(&mut app, "i");
    app.take_jobs();
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        "firefox".into(),
        Err(Failure {
            reason: "the program authority did not answer in time".into(),
            definite: false,
        }),
    ));
    status(
        &mut app,
        "firefox",
        &answer(
            "none",
            "install\tfailed\tno route",
            "current",
            &firefox(None, None),
        ),
    );
    assert_eq!(app.message(), "The install of Firefox did not start");
}

/// The launcher's Install row opens the window at an application: one the
/// image declares is selected, any other name leaves the first.
#[test]
fn a_selected_name_opens_the_window_at_its_entry() {
    let mut app = app();
    assert_eq!(app.selected(), Some("firefox"));
    assert!(app.select_name("mail"));
    assert_eq!(app.selected(), Some("mail"));
    assert!(!app.select_name("news"));
    assert_eq!(app.selected(), Some("mail"));
    assert!(app.select_name("firefox"));
    assert_eq!(app.selected(), Some("firefox"));
}

/// `f` opens the folders a Flathub application's account is granted:
/// a typed folder is shared through root, a selected one stopped, each
/// change read back from root's table; a built-in application has none.
#[test]
fn the_folders_panel_lists_shares_and_stops_sharing() {
    use td_software::app::FolderAction;
    use td_software::grants::{Access, Grant};
    let mut app = opened();
    key(&mut app, "f");
    assert_eq!(app.folders_of(), Some("firefox"));
    assert_eq!(app.take_jobs(), [Job::Grants("firefox".into())]);
    // Nothing more is asked while the listing is out.
    assert_eq!(
        app.folder_actions(),
        [
            (FolderAction::ShareReadOnly, false),
            (FolderAction::ShareWritable, false),
            (FolderAction::StopSharing, false),
            (FolderAction::Back, true),
        ]
    );
    let pictures = Grant {
        access: Access::ReadOnly,
        path: "My Pictures".into(),
    };
    app.reply(Reply::Grants("firefox".into(), Ok(vec![pictures.clone()])));
    assert_eq!(app.folder_grants(), std::slice::from_ref(&pictures));
    let details: Vec<String> = app.details().into_iter().map(|(line, _)| line).collect();
    assert!(details
        .iter()
        .any(|line| line == "> ~/My Pictures (read-only)"));
    // Share one writable: typed, Tab switches the access twice, Return.
    key(&mut app, "w");
    for chord in ["~", "/", "D", "o", "c", "s", " ", "x", "Backspace"] {
        key(&mut app, chord);
    }
    key(&mut app, "Tab");
    key(&mut app, "Tab");
    assert_eq!(
        app.folder_actions(),
        [(FolderAction::Share, true), (FolderAction::Cancel, true)]
    );
    key(&mut app, "Return");
    assert_eq!(
        app.take_jobs(),
        [Job::Grant(
            "firefox".into(),
            Access::ReadWrite,
            "Docs ".into()
        )]
    );
    app.reply(Reply::Changed("firefox".into(), Ok("added")));
    assert!(app
        .message()
        .contains("reaches ~/Docs  writable from its next launch"));
    // The change is read back from root.
    assert_eq!(app.take_jobs(), [Job::Grants("firefox".into())]);
    app.reply(Reply::Grants(
        "firefox".into(),
        Ok(vec![
            Grant {
                access: Access::ReadWrite,
                path: "Docs ".into(),
            },
            pictures,
        ]),
    ));
    // Stop sharing the second.
    key(&mut app, "Down");
    key(&mut app, "x");
    assert_eq!(
        app.take_jobs(),
        [Job::Revoke("firefox".into(), "My Pictures".into())]
    );
    app.reply(Reply::Changed(
        "firefox".into(),
        Err(Failure {
            reason: "the grant table is busy with another change; ask again".into(),
            definite: true,
        }),
    ));
    assert!(app
        .message()
        .starts_with("Nothing changed: the grant table is busy"));
    assert_eq!(app.take_jobs(), [Job::Grants("firefox".into())]);
    // Escape cancels typing, then closes the panel; the window's keys
    // are its own again.
    app.reply(Reply::Grants("firefox".into(), Ok(Vec::new())));
    key(&mut app, "r");
    key(&mut app, "Escape");
    assert_eq!(app.folders_of(), Some("firefox"));
    key(&mut app, "Return");
    assert!(
        app.take_jobs().is_empty(),
        "Return outside typing shares nothing"
    );
    key(&mut app, "Escape");
    assert_eq!(app.folders_of(), None);
    key(&mut app, "Down");
    assert_eq!(app.selected(), Some("mail"));
    key(&mut app, "f");
    assert_eq!(app.folders_of(), None);
    assert!(app.take_jobs().is_empty());
    assert!(app
        .message()
        .contains("this panel is for Flathub applications"));
}

fn runtime_record(name: &str, installed: bool, progress: Option<Progress>) -> String {
    let exact_ref = registry::runtimes(&UNLIMITED)
        .unwrap()
        .into_iter()
        .find(|r| r.name == name)
        .unwrap()
        .flathub
        .unwrap();
    let current = if installed {
        format!("current=1\tserves\ncurrent.runtime={exact_ref}\t{RUNTIME_COMMIT}\t1759000000\t100000000\n")
    } else {
        "current=none\n".into()
    };
    format!("format=1\nname={name}\nkind=runtime\n{current}previous=none\nchecked=1760000000\nrefused=none\nprogress={}\n",
        progress.map_or_else(|| "none".into(), |p| p.render()))
}

#[test]
fn runtimes_install_update_and_remove_but_never_launch_delete_data_or_grant() {
    let runtimes = registry::runtimes(&UNLIMITED).unwrap();
    let mut app = App::new(
        runtimes.clone(),
        None,
        Surface::new(1024, 768, Scale::default()).unwrap(),
    );
    app.tick(0);
    assert_eq!(app.take_jobs().len(), runtimes.len());
    let name = "freedesktop-sdk-25-08";
    app.select_name(name);
    status(
        &mut app,
        name,
        &answer(
            "none",
            "none",
            "current",
            &runtime_record(name, false, None),
        ),
    );
    assert_eq!(app.actions(), [(Action::Install, true)]);
    key(&mut app, "i");
    assert_eq!(
        app.take_jobs(),
        [Job::Operation(snapshot::Operation::Install, name.into())]
    );
    app.reply(Reply::Operation(
        snapshot::Operation::Install,
        name.into(),
        Ok(()),
    ));
    status(
        &mut app,
        name,
        &answer(
            "none",
            "install\tok",
            "current",
            &runtime_record(name, true, None),
        ),
    );
    assert_eq!(
        app.actions(),
        [(Action::Update, true), (Action::Remove, true)]
    );
    for chord in ["l", "D", "f"] {
        key(&mut app, chord);
    }
    assert!(app.take_jobs().is_empty());
    assert!(!app
        .details()
        .iter()
        .any(|(line, _)| line.contains("application commit")));
    key(&mut app, "c");
    assert_eq!(
        app.take_jobs(),
        [Job::Operation(snapshot::Operation::Update, name.into())]
    );
    app.reply(Reply::Operation(
        snapshot::Operation::Update,
        name.into(),
        Ok(()),
    ));
    status(
        &mut app,
        name,
        &answer(
            "none",
            "update\tok",
            "current",
            &runtime_record(name, true, None),
        ),
    );
    key(&mut app, "x");
    assert!(app.dialog_open());
    assert!(app.take_jobs().is_empty());
    let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
    assert!(text.contains("Sandboxes using it cannot start again"));
    key(&mut app, "Tab");
    key(&mut app, "Return");
    assert_eq!(
        app.take_jobs(),
        [Job::Operation(snapshot::Operation::Remove, name.into())]
    );
    // A runtime wire record cannot masquerade as an application or another runtime.
    assert!(snapshot::parse(
        "firefox",
        &answer("none", "none", "current", &runtime_record(name, true, None))[3..]
    )
    .is_err());
    assert!(snapshot::parse(
        "freedesktop-platform-25-08",
        &answer("none", "none", "current", &runtime_record(name, true, None))[3..]
    )
    .is_err());
}

#[test]
fn firefox_shows_its_runtime_download_then_its_own_and_forgets_failed_progress() {
    let mut catalog = applications();
    catalog.extend(registry::runtimes(&UNLIMITED).unwrap());
    let mut app = App::new(
        catalog,
        None,
        Surface::new(1024, 768, Scale::default()).unwrap(),
    );
    app.tick(0);
    app.take_jobs();
    let name = "freedesktop-platform-25-08";
    status(
        &mut app,
        name,
        &answer(
            "none",
            "none",
            "current",
            &runtime_record(name, false, None),
        ),
    );
    status(
        &mut app,
        "firefox",
        &answer("install", "none", "current", &firefox(None, None)),
    );
    app.tick(1000);
    assert!(app.take_jobs().contains(&Job::Status(name.into())));
    let mut progress = Progress {
        stage: Stage::Fetch,
        part: Some(snapshot::Part::Runtime),
        objects: 10,
        objects_known: 100,
        objects_bound: 1000,
        bytes: 1_000_000,
        bytes_bound: 1_000_000_000,
    };
    status(
        &mut app,
        name,
        &answer(
            "none",
            "none",
            "current",
            &runtime_record(name, false, Some(progress)),
        ),
    );
    app.tick(3000);
    progress.bytes = 5_000_000;
    progress.objects = 50;
    status(
        &mut app,
        name,
        &answer(
            "none",
            "none",
            "current",
            &runtime_record(name, false, Some(progress)),
        ),
    );
    let details = app
        .details()
        .into_iter()
        .map(|(s, _)| s)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        details.contains("Working: Fetching the runtime."),
        "{details}"
    );
    assert!(
        details.contains("5.0 MB downloaded; 50 of 100"),
        "{details}"
    );
    assert!(details.contains("2.0 MB/s observed; 2s"), "{details}");
    assert!(!details.contains('%'));
    // The same counter is not new progress and never divides by zero.
    status(
        &mut app,
        name,
        &answer(
            "none",
            "none",
            "current",
            &runtime_record(name, false, Some(progress)),
        ),
    );
    app.tick(9000);
    assert!(app
        .details()
        .iter()
        .any(|(s, _)| s.contains("waiting for download progress")));
    app.reply(Reply::Status(
        name.into(),
        Box::new(Err("disconnected".into())),
    ));
    assert!(!app.details().iter().any(|(s, _)| s.contains("5.0 MB")));
    // New application stage starts its own measurement.
    progress.part = Some(snapshot::Part::Application);
    progress.bytes = 100;
    progress.objects = 1;
    status(
        &mut app,
        "firefox",
        &answer("install", "none", "current", &firefox(None, Some(progress))),
    );
    let details = app
        .details()
        .into_iter()
        .map(|(s, _)| s)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(details.contains("Fetching the application"));
    assert!(details.contains("measuring download speed; 0s"));
    assert!(!details.contains("Fetching the runtime"));
}

#[test]
fn entry_details_return_whole_or_empty_under_the_window_allowance() {
    let runtime = "freedesktop-sdk-25-08";
    let progress = Progress {
        stage: Stage::Fetch,
        part: Some(snapshot::Part::Runtime),
        objects: 1234,
        objects_known: 2345,
        objects_bound: 10000,
        bytes: 1234567,
        bytes_bound: 5000000,
    };
    for (name, state) in [
        (
            "firefox",
            answer(
                "none",
                "none",
                "current",
                &firefox(Some(generation(true)), None),
            ),
        ),
        (
            runtime,
            answer(
                "none",
                "none",
                "current",
                &runtime_record(runtime, false, Some(progress)),
            ),
        ),
    ] {
        let details = |admission| {
            let mut catalog = applications();
            catalog.extend(registry::runtimes(&UNLIMITED).unwrap());
            let mut app = App::with_admission(
                admission,
                catalog,
                None,
                Surface::new(1024, 768, Scale::default()).unwrap(),
            );
            assert!(app.select_name(name));
            status(&mut app, name, &state);
            app.details()
        };
        let expected = details(td_alloc::Alloc::UNLIMITED);
        assert!(expected
            .iter()
            .any(|(line, _)| line.starts_with(if name == runtime {
                "Working:"
            } else {
                "Version:"
            })));
        let mut completed = false;
        for attempts in 0..256 {
            let lines = details(td_alloc::Alloc::new(attempts));
            if !lines.is_empty() {
                assert!(attempts > 0);
                assert_eq!(lines, expected);
                completed = true;
                break;
            }
        }
        assert!(completed);
    }
}

#[test]
fn runtime_catalog_growth_is_atomic_when_reservation_is_refused() {
    let mut succeeded = false;
    for allowance in 0..32 {
        let mut catalog = applications();
        catalog.shrink_to_fit();
        assert_eq!(catalog.capacity(), catalog.len());
        let before = catalog.clone();
        let result = registry::append_runtimes(&td_alloc::Alloc::new(allowance), &mut catalog);
        if result.is_ok() {
            assert_eq!(
                catalog.len(),
                before.len() + registry::runtimes(&UNLIMITED).unwrap().len()
            );
            assert!(allowance > 0);
            succeeded = true;
            break;
        }
        assert_eq!(result, Err(td_alloc::Error));
        assert_eq!(catalog, before);
    }
    assert!(succeeded);
    let mut showed = false;
    for attempts in 0..32 {
        let mut app = App::with_admission(
            td_alloc::Alloc::new(attempts),
            registry::runtimes(&UNLIMITED).unwrap(),
            None,
            Surface::new(1024, 768, Scale::default()).unwrap(),
        );
        let name = "freedesktop-sdk-25-08";
        app.select_name(name);
        status(
            &mut app,
            name,
            &answer("none", "none", "current", &runtime_record(name, true, None)),
        );
        key(&mut app, "x");
        assert_eq!(app.selected(), Some(name));
        assert!(app.take_jobs().is_empty());
        if app.dialog_open() {
            let (_, _, text) = td_ui::driven::text(&app.frame()).unwrap();
            assert!(
                text.contains("Sandboxes using it cannot start again"),
                "{text}"
            );
            assert!(attempts > 0);
            showed = true;
            break;
        }
    }
    assert!(showed);
}

#[test]
fn folder_choices_are_complete_or_empty_without_changing_the_panel() {
    use td_software::app::FolderAction::*;
    let surface = Surface::new(1024, 768, Scale::default()).unwrap();
    for attempts in 0..=4 {
        let mut app = App::with_admission(
            td_alloc::Alloc::new(attempts),
            applications(),
            None,
            surface,
        );
        key(&mut app, "f");
        assert_eq!(app.take_jobs(), [Job::Grants("firefox".into())]);
        let choices = app.folder_actions();
        assert_eq!(app.folders_of(), Some("firefox"));
        assert!(app.take_jobs().is_empty());
        if !choices.is_empty() {
            assert!(attempts > 0);
            assert_eq!(
                choices,
                [
                    (ShareReadOnly, false),
                    (ShareWritable, false),
                    (StopSharing, false),
                    (Back, true)
                ]
            );
            return;
        }
    }
    panic!("no allowance admitted the folder list");
}
