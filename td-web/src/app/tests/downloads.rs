use super::*;

#[test]
fn attachment_retains_only_the_safe_name_and_saves_it_verbatim() {
    let temp = home();
    let header = format!(
        "attachment; extra={}; filename=../hello.pdf",
        "x".repeat(200 << 10)
    );
    let table = Arc::new(Table::default().reply(
        "https://example.org/file",
        200,
        &[
            ("content-type", "application/octet-stream"),
            ("content-disposition", &header),
        ],
        b"%PDF-1.7 test",
    ));
    let mut app = app_over(table.clone());
    app.home = Some(temp.to_path_buf());
    typed(&mut app, "example.org/file");
    assert!(app.current.doc.holds());
    assert_eq!(app.current.doc.save_name.as_deref(), Some("_hello.pdf"));
    key(&mut app, "C-s");
    assert!(save_done(&mut app).contains("_hello.pdf"));
    assert_eq!(
        std::fs::read(temp.join("Downloads/_hello.pdf")).unwrap(),
        b"%PDF-1.7 test"
    );
    assert_eq!(table.urls(), ["https://example.org/file"]);
    idle(&app);
}

#[test]
fn html_attachments_are_offered_for_saving_without_running_or_refetching_them() {
    let temp = home();
    let markup = b"<title>Should not open</title><script src='/script.js'></script>";
    let table = Arc::new(
        Table::default()
            .reply(
                "https://example.org/file",
                200,
                &[
                    ("content-type", "text/html"),
                    ("content-disposition", "inline"),
                    ("content-disposition", "AtTaChMeNt ; filename=test.html"),
                ],
                markup,
            )
            .reply(
                "https://example.org/empty",
                200,
                &[
                    ("content-type", "text/plain"),
                    ("content-disposition", "attachment"),
                ],
                b"",
            )
            .reply(
                "https://example.org/inline",
                200,
                &[
                    ("content-type", "text/plain"),
                    ("content-disposition", "inline; filename=attachment"),
                ],
                b"inline",
            ),
    );
    let mut a = app_over(table.clone());
    a.script = true;
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org/file");
    assert!(a.current.doc.holds());
    assert!(a.current.doc.script.is_none());
    assert!(framed_text(&mut a).contains("attachment"));
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("test.html"));
    assert_eq!(
        std::fs::read(temp.join("Downloads/test.html")).unwrap(),
        markup
    );
    assert_eq!(table.urls(), ["https://example.org/file"]);
    typed(&mut a, "example.org/empty");
    assert!(a.current.doc.holds());
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("saved 0 bytes"));
    typed(&mut a, "example.org/inline");
    assert!(!a.current.doc.holds());
    idle(&a);
}

#[test]
fn a_source_reload_can_receive_a_one_time_attachment() {
    let temp = home();
    let mut a = app(latin_page());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org");
    key(&mut a, "C-u");
    settle(&mut a);
    assert!(a.current.doc.source);
    let table = Arc::new(Table::default().reply(
        "https://example.org/",
        200,
        &[
            ("content-type", "text/html"),
            ("content-disposition", "attachment; filename=once.html"),
        ],
        b"single",
    ));
    a.fetcher = table.clone();
    key(&mut a, "C-r");
    settle(&mut a);
    assert!(a.current.doc.holds());
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("once.html"));
    assert_eq!(
        std::fs::read(temp.join("Downloads/once.html")).unwrap(),
        b"single"
    );
    assert_eq!(table.urls(), ["https://example.org/"]);
    idle(&a);
}

#[test]
fn saving_source_keeps_the_redirects_public_restriction() {
    let temp = home();
    let target = "https://other.test/index.html";
    let table = Arc::new(
        Table::default()
            .reply("https://example.org/", 302, &[("location", target)], b"")
            .page(target, "text/html", "<title>Other host</title>"),
    );
    let mut a = app_over(table.clone());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org/");
    key(&mut a, "C-u");
    settle(&mut a);
    assert!(a.current.doc.source);
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("saved "));
    assert_eq!(
        table.reach(),
        [
            ("https://example.org/".into(), false),
            (target.into(), true),
            (target.into(), true)
        ]
    );
}

#[test]
fn a_partial_reply_cannot_be_saved_as_a_complete_file() {
    let temp = home();
    let target = "https://example.org/part";
    let mut a = app(Table::default().reply(
        target,
        206,
        &[
            ("content-disposition", "attachment"),
            ("content-length", "3"),
            ("content-range", "bytes 0-2/5"),
        ],
        b"abc",
    ));
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org/part");
    assert!(!a.current.doc.holds());
    key(&mut a, "C-s");
    assert!(a
        .status_text()
        .contains("not saved: the server answered 206"));
    a.save_link(Url::parse(target).unwrap(), crate::app::Chooser::Person);
    assert!(save_done(&mut a).contains("not saved: the server answered 206"));
    assert!(downloaded(&temp).is_empty());
}

#[test]
fn downloads_cancel_only_the_fetch_and_keep_results_until_cleared() {
    let temp = home();
    let (gate, release) = gate(downloads_site(), &["https://example.org/notes.txt"]);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    type_address(&mut a, "example.org/notes.txt");
    release.send(()).unwrap();
    settle(&mut a);
    key(&mut a, "C-s");
    wait(&mut a, |_| out(&gate) == 2);
    key(&mut a, "C-j");
    let frame = framed_text(&mut a);
    assert!(
        frame.contains("Cancel download") && frame.contains("Fetching"),
        "{frame}"
    );
    key(&mut a, "Return");
    assert!(a.saving.is_none());
    release.send(()).unwrap();
    idle(&a);
    assert!(downloaded(&temp).is_empty());
    key(&mut a, "C-s");
    release.send(()).unwrap();
    assert!(save_done(&mut a).contains("notes.txt"));
    key(&mut a, "C-j");
    let frame = framed_text(&mut a);
    assert!(
        frame.contains("saved 10 bytes") && frame.contains("save stopped"),
        "{frame}"
    );
    key(&mut a, "Return");
    key(&mut a, "C-j");
    assert!(framed_text(&mut a).contains("No downloads"));
    assert_eq!(downloaded(&temp), ["notes.txt"]);
    key(&mut a, "Escape");
    idle(&a);
    temp.cleanup().unwrap();
}

#[test]
fn download_history_is_local_to_a_privacy_mode() {
    let temp = home();
    let mut a = app(downloads_site());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, "example.org/report");
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("report.pdf"));
    key(&mut a, "C-S-p");
    key(&mut a, "C-j");
    let frame = framed_text(&mut a);
    assert!(
        frame.contains("No downloads") && !frame.contains("report.pdf"),
        "{frame}"
    );
}

#[test]
fn download_progress_counts_only_written_bytes_and_cancels_mid_write() {
    use std::io;
    struct Cancel<'a>(&'a SaveState);
    impl io::Write for Cancel<'_> {
        fn write(&mut self, part: &[u8]) -> io::Result<usize> {
            if self.0.written.load(Ordering::Acquire) > 0 {
                assert!(self.0.cancel());
            }
            Ok(part.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let state = SaveState {
        total: AtomicUsize::new(0),
        written: AtomicUsize::new(usize::MAX),
        phase: AtomicU8::new(WRITING),
        admission: td_alloc::Alloc::UNLIMITED,
        columns: 78,
    };
    let body = vec![42; 143701];
    let result = state.write(&mut Cancel(&state), &body, None, Some(body.len()), |_| {
        Ok(())
    });
    assert!(
        matches!(result,Err(save::Refusal::Write(why)) if why.kind()==io::ErrorKind::Interrupted)
    );
    assert_eq!(state.written.load(Ordering::Acquire), 131072);
    assert!(!state.publish());
}

#[test]
fn cancellation_after_the_last_chunk_prevents_publication() {
    let temp = home();
    let directory = File::open(temp.join("Downloads")).unwrap();
    let state = SaveState {
        total: AtomicUsize::new(0),
        written: AtomicUsize::new(usize::MAX),
        phase: AtomicU8::new(WRITING),
        admission: td_alloc::Alloc::UNLIMITED,
        columns: 78,
    };
    let result = save::store_with(
        &state.admission,
        &directory,
        "whole.bin",
        |file| state.write(file, b"whole", None, Some(5), |_| Ok(())),
        || {
            assert_eq!(state.phase.load(Ordering::SeqCst), SYNCING);
            assert!(state.cancel());
            state.publish()
        },
    );
    assert!(result.is_err());
    assert!(downloaded(&temp).is_empty());
}

#[test]
fn a_download_finishing_updates_the_open_menu() {
    let temp = home();
    let (gate, release) = gate(downloads_site(), &["https://example.org/notes.txt"]);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    type_address(&mut a, "example.org/notes.txt");
    release.send(()).unwrap();
    settle(&mut a);
    key(&mut a, "C-s");
    key(&mut a, "C-j");
    release.send(()).unwrap();
    save_done(&mut a);
    let frame = framed_text(&mut a);
    assert!(frame.contains("saved 10 bytes"));
    assert!(frame.contains("Cancel download"), "the rows stay: {frame}");
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert!(a.status_text().contains("list cleared"));
    key(&mut a, "C-s");
    wait(&mut a, |_| out(&gate) == 3);
    key(&mut a, "C-S-p");
    assert!(a.escape_save());
    release.send(()).unwrap();
    idle(&a);
    key(&mut a, "C-j");
    assert!(framed_text(&mut a).contains("No downloads"));
}

#[test]
fn saving_a_page_restored_from_history_downloads_the_current_bytes() {
    let temp = home();
    let url = "https://example.org/report.html";
    let old = Arc::new(site().reply(
        url,
        200,
        &[
            ("content-type", "text/html"),
            ("cache-control", "public, max-age=300"),
        ],
        b"<p>earlier",
    ));
    let mut a = app_over(old.clone());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, url);
    typed(&mut a, "example.org/b");
    let fresh = Arc::new(Table::default().page(url, "text/html", "<p>latest"));
    a.fetcher = fresh.clone();
    key(&mut a, "M-Left");
    settle(&mut a);
    assert!(page_text(&a).contains("earlier"));
    assert!(fresh.urls().is_empty());
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("report.html"));
    assert_eq!(fresh.urls(), [url]);
    assert_eq!(
        std::fs::read(temp.join("Downloads/report.html")).unwrap(),
        b"<p>latest"
    );
}

#[test]
fn a_large_answer_is_held_marked_as_a_download_or_not() {
    let temp = home();
    let bytes = vec![b'a'; fetch::MAX_DOCUMENT as usize + 1];
    let file = "https://example.org/large";
    let page = "https://example.org/page";
    let table = Arc::new(
        Table::default()
            .reply(
                file,
                200,
                &[
                    ("content-type", "text/html"),
                    ("content-disposition", "attachment; filename=big.html"),
                ],
                &bytes,
            )
            .reply(page, 200, &[("content-type", "text/html")], &bytes),
    );
    let mut a = app_over(table.clone());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, file);
    assert!(a.current.doc.holds());
    assert!(a.renderer.budget().used() >= bytes.len());
    assert!(downloaded(&temp).is_empty());
    key(&mut a, "C-s");
    assert!(save_done(&mut a).contains("big.html"));
    assert_eq!(
        std::fs::read(temp.join("Downloads/big.html")).unwrap(),
        bytes
    );
    // A page of more than its parts hold is not shown: it is offered too.
    typed(&mut a, page);
    assert!(a.current.doc.holds());
    let frame = framed_text(&mut a);
    assert!(frame.contains("too large to show"), "{frame}");
    assert!(frame.contains("Ctrl+S saves it"), "{frame}");
    key(&mut a, "C-s");
    assert!(
        save_done(&mut a).contains("saved 16777217 bytes"),
        "{}",
        a.status_text()
    );
    assert_eq!(table.urls(), [file, page], "each asked for once");
    idle(&a);
}

/// What is past the most td-web holds is not opened: the page in its place
/// says so, and `Ctrl+S` asks again and writes the answer as it arrives.
#[test]
fn what_is_too_large_to_open_is_saved_from_the_page_that_says_so() {
    let temp = home();
    let whole = b"as long as it says";
    let file = "https://example.org/disk.img";
    let answers = Table::default().reply(
        file,
        200,
        &[("content-type", "application/octet-stream")],
        whole,
    );
    let table = Arc::new(answers.claiming(file, fetch::MAX_HELD + 1));
    let mut a = app_over(table.clone());
    a.home = Some(temp.to_path_buf());
    typed(&mut a, file);
    assert!(!a.current.doc.holds());
    let frame = framed_text(&mut a);
    assert!(frame.contains(fetch::LARGE), "{frame}");
    assert!(frame.contains("Ctrl+S saves it in Downloads"), "{frame}");
    key(&mut a, "C-s");
    let said = save_done(&mut a);
    assert!(said.contains("disk.img"), "{said}");
    assert_eq!(
        std::fs::metadata(temp.join("Downloads/disk.img"))
            .unwrap()
            .len(),
        whole.len() as u64
    );
    assert_eq!(table.urls(), [file, file]);
    idle(&a);
}

/// Four saves run beside one another, each with its row; the fifth is
/// refused in words, the same file twice is not begun, and one cancelled
/// leaves the others.
#[test]
fn saves_run_beside_each_other_up_to_their_places() {
    let temp = home();
    let url = |n: usize| format!("https://example.org/{n}.bin");
    let urls: Vec<String> = (1..=5).map(url).collect();
    let table = urls.iter().fold(Table::default(), |table, url| {
        table.reply(url, 200, &[("content-type", "x/y")], b"bytes")
    });
    let held: Vec<&str> = urls.iter().map(String::as_str).collect();
    let (gate, release) = gate(table, &held);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    let save =
        |a: &mut App, url: &str| a.save_link(Url::parse(url).unwrap(), crate::app::Chooser::Person);
    for url in &urls[..4] {
        save(&mut a, url);
        assert_eq!(a.status_text(), "saving in Downloads");
    }
    save(&mut a, &urls[0]);
    assert_eq!(a.status_text(), "this file is being saved already");
    save(&mut a, &urls[4]);
    assert_eq!(a.status_text(), crate::app::saving::SAVES_FULL);
    wait(&mut a, |_| out(&gate) == 4);
    key(&mut a, "C-j");
    let frame = framed_text(&mut a);
    for row in ["Cancel download 1", "Cancel download 4"] {
        assert!(frame.contains(row), "{row} in {frame}");
    }
    // The first row is the newest.
    key(&mut a, "Return");
    for _ in 0..4 {
        release.send(()).unwrap();
    }
    save_done(&mut a);
    assert_eq!(downloaded(&temp), ["1.bin", "2.bin", "3.bin"]);
    // Its place is free once its thread has ended.
    wait(&mut a, |a| a.savers.load(Ordering::SeqCst) == 0);
    save(&mut a, &urls[4]);
    release.send(()).unwrap();
    assert!(save_done(&mut a).contains("5.bin"));
}

/// A download that has come far is not lost to a stray `Escape`, nor to a
/// window closed once.
#[test]
fn a_long_download_ends_by_its_row_or_a_second_close() {
    let temp = home();
    let notes = "https://example.org/notes.txt";
    let (gate, release) = gate(downloads_site(), &[notes]);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    a.save_link(Url::parse(notes).unwrap(), crate::app::Chooser::Person);
    wait(&mut a, |_| out(&gate) == 1);
    let far = |a: &App, bytes| {
        let job = a.saving.iter().next().unwrap();
        job.state.written.store(bytes, Ordering::Release);
    };
    // Out of the address row, where Escape is its own.
    key(&mut a, "Escape");
    far(&a, crate::app::saving::LONG + 1);
    key(&mut a, "Escape");
    assert!(a.saving.is_some());
    assert!(a.status_text().contains("Ctrl+J"), "{}", a.status_text());
    key(&mut a, "C-q");
    assert!(!a.quit);
    assert!(a.status_text().contains("close again"));
    // The same key, still down, is no answer; nor is a close after the
    // person went on, by the pointer too.
    let press = |a: &mut App, input| {
        a.input(input, &mut Board::default());
    };
    for _ in 0..3 {
        press(
            &mut a,
            Input::Key {
                chord: "C-q",
                repeat: true,
            },
        );
    }
    assert!(!a.quit);
    press(
        &mut a,
        Input::Wheel {
            rows: 1,
            columns: 0,
        },
    );
    press(&mut a, Input::Close);
    assert!(!a.quit);
    key(&mut a, "C-q");
    assert!(a.quit);
    a.quit = false;
    far(&a, crate::app::saving::LONG);
    key(&mut a, "Escape");
    assert!(a.saving.is_none(), "a short one goes at once");
    release.send(()).unwrap();
    idle(&a);
}

/// All a save has written is the disk's only once it has a name: `Escape`
/// leaves a long one alone until then, whatever it is at.
#[test]
fn escape_leaves_a_long_save_alone_in_each_phase() {
    let temp = home();
    let notes = "https://example.org/notes.txt";
    let (gate, release) = gate(downloads_site(), &[notes]);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    let long = crate::app::saving::LONG;
    for (at, phase) in [FETCHING, WRITING, SYNCING, PUBLISHING]
        .into_iter()
        .enumerate()
    {
        a.save_link(Url::parse(notes).unwrap(), crate::app::Chooser::Person);
        wait(&mut a, |_| out(&gate) == at + 1);
        let set = |a: &App, phase, bytes| {
            let job = a.saving.iter().next().unwrap();
            job.state.written.store(bytes, Ordering::Release);
            job.state.phase.store(phase, Ordering::SeqCst);
        };
        set(&a, phase, long + 1);
        assert!(!a.escape_save(), "{phase}");
        assert!(a.saving.is_some(), "{phase}");
        let job = a.saving.iter().next().unwrap();
        assert_eq!(job.state.phase.load(Ordering::SeqCst), phase);
        // Closing waits for all but one still fetching.
        assert_eq!(a.saving.long(), phase == FETCHING, "{phase}");
        set(&a, phase, long);
        assert!(!a.saving.long());
        assert_eq!(a.escape_save(), phase != PUBLISHING, "{phase}");
        if phase == PUBLISHING {
            set(&a, FETCHING, long);
            assert!(a.escape_save());
        }
        release.send(()).unwrap();
        idle(&a);
    }
}

/// Leaving the window, or a middle press in it, takes the asking to close
/// back as any other act there does.
#[test]
fn a_close_after_leaving_the_window_asks_again() {
    let temp = home();
    let notes = "https://example.org/notes.txt";
    let (gate, release) = gate(downloads_site(), &[notes]);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    a.save_link(Url::parse(notes).unwrap(), crate::app::Chooser::Person);
    wait(&mut a, |_| out(&gate) == 1);
    let job = a.saving.iter().next().unwrap();
    let far = crate::app::saving::LONG + 1;
    job.state.written.store(far, Ordering::Release);
    let press = |a: &mut App, input| {
        a.input(input, &mut Board::default());
    };
    let asked = |a: &App| !a.quit && a.status_text().contains("close again");
    press(&mut a, Input::Close);
    assert!(asked(&a), "{}", a.status_text());
    press(&mut a, Input::Focus(false));
    assert!(!asked(&a), "said no more: {}", a.status_text());
    press(&mut a, Input::Focus(true));
    press(&mut a, Input::Close);
    assert!(asked(&a), "{}", a.status_text());
    let page = a.page_rect();
    a.middle(page.x + 5, page.y + 5);
    key(&mut a, "C-w");
    assert!(asked(&a), "{}", a.status_text());
    press(&mut a, Input::Close);
    assert!(a.quit);
    assert!(a.saving.iter().next().unwrap().state.cancel());
    release.send(()).unwrap();
    idle(&a);
}

/// One of two saves ending is shown by the tick that sees it, whatever the
/// other is doing.
#[test]
fn a_save_that_ends_beside_another_is_drawn() {
    let temp = home();
    let urls = ["https://example.org/1.bin", "https://example.org/2.bin"];
    let table = urls.iter().fold(Table::default(), |table, url| {
        table.reply(url, 200, &[("content-type", "x/y")], b"bytes")
    });
    let (gate, release) = gate(table, &urls);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    for url in urls {
        a.save_link(Url::parse(url).unwrap(), crate::app::Chooser::Person);
    }
    wait(&mut a, |_| out(&gate) == 2);
    release.send(()).unwrap();
    for _ in 0..600_000 {
        a.redraw = false;
        a.poll(0);
        if a.saving.iter().count() == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
    assert_eq!(a.saving.iter().count(), 1);
    assert!(a.redraw, "{}", a.status_text());
    release.send(()).unwrap();
    save_done(&mut a);
    idle(&a);
}

/// A download has one number while it runs: another that ends under the
/// open list leaves each row's number that of the line above it.
#[test]
fn a_download_keeps_its_number_as_others_end() {
    let temp = home();
    let urls = ["https://example.org/1.bin", "https://example.org/2.bin"];
    let table = urls.iter().fold(Table::default(), |table, url| {
        table.reply(url, 200, &[("content-type", "x/y")], b"bytes")
    });
    let (gate, release) = gate(table, &urls);
    let mut a = app_over(gate.clone());
    a.home = Some(temp.to_path_buf());
    for (n, url) in urls.iter().enumerate() {
        a.save_link(Url::parse(url).unwrap(), crate::app::Chooser::Person);
        wait(&mut a, |_| out(&gate) == n + 1);
    }
    key(&mut a, "C-j");
    let frame = framed_text(&mut a);
    for line in ["1. Fetching", "2. Fetching"] {
        assert!(frame.contains(line), "{line} in {frame}");
    }
    release.send(()).unwrap();
    wait(&mut a, |a| a.saving.iter().count() == 1);
    let (left, url) = {
        let job = a.saving.iter().next().unwrap();
        (job.number, job.url.text().to_string())
    };
    assert!(url.contains(&format!("/{left}.bin")), "{left} is {url}");
    let frame = framed_text(&mut a);
    assert!(frame.contains(&format!("{left}. Fetching")), "{frame}");
    assert!(!frame.contains(&format!("{}. ", 3 - left)), "{frame}");
    // The next takes the number that is free.
    key(&mut a, "Escape");
    let ended = urls[2 - left];
    a.save_link(Url::parse(ended).unwrap(), crate::app::Chooser::Person);
    let numbers: Vec<usize> = a.saving.iter().map(|job| job.number).collect();
    assert_eq!(numbers, [3 - left, left]);
    release.send(()).unwrap();
    release.send(()).unwrap();
    save_done(&mut a);
    idle(&a);
}

/// A known size permits an early offer. Without one the prefix crosses
/// the document bound. Both answers exceed the old held-body limit.
#[test]
fn a_one_time_download_continues_the_navigation_and_the_form() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    const CHUNK: usize = td_fetch_client::Download::FRAME_CAPACITY;
    const SIZE: usize = 100 << 20;
    if std::env::var_os("TD_WEB_ONCE_TEST").is_none() {
        let runtime = td_fs::TempDir::new("td-once").unwrap();
        let directory = runtime.join("td-fetch");
        std::fs::create_dir(&directory).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(directory.join("socket")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("TD_WEB_ONCE_TEST", "1")
            .arg("a_one_time_download_continues_the_navigation_and_the_form")
            .arg("--nocapture")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    struct Once {
        calls: AtomicUsize,
        retries: AtomicUsize,
        pdf: bool,
        form: bool,
        cancel: bool,
        corrupt: bool,
    }
    fn serve(
        mut peer: UnixStream,
        form: bool,
        cancel: bool,
        corrupt: bool,
        pdf: bool,
        size: usize,
    ) {
        let mut reader = BufReader::new(&peer);
        let mut request = String::new();
        while !request.ends_with("\n\n") {
            assert_ne!(reader.read_line(&mut request).unwrap(), 0);
        }
        let method = if form {
            "method POST\n"
        } else {
            "method GET\n"
        };
        assert!(request.contains(method));
        assert!(request.contains("\nstream\nbulk\nnavigation\n"));
        if form {
            let mut bytes = [0; 3];
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"x=y");
        }
        drop(reader);
        let kind = if pdf {
            "application/pdf"
        } else {
            "application/octet-stream"
        };
        write!(
            peer,
            "td-fetch 1\nstatus 200\nheader content-type: {kind}\n"
        )
        .unwrap();
        writeln!(peer, "header link: {}", "a".repeat(16 << 10)).unwrap();
        // Decoded responses have no wire content length.
        if pdf || (form && !corrupt) {
            writeln!(peer, "header content-length: {size}").unwrap();
        }
        peer.write_all(b"stream\n\n").unwrap();
        for i in 0..size / CHUNK {
            if corrupt && i == 400 {
                let _ = peer.write_all(b"error refused: content decoding: bad checksum\n");
                return;
            }
            if cancel && i == 400 {
                let mut one = [0];
                let _ = peer.read(&mut one);
                return;
            }
            let mut block = [i as u8; CHUNK];
            if pdf && i == 0 {
                block[..5].copy_from_slice(b"%PDF-");
            }
            if writeln!(peer, "chunk {CHUNK}")
                .and_then(|()| peer.write_all(&block))
                .is_err()
            {
                return;
            }
        }
        let _ = peer.write_all(b"end\n");
    }

    impl Fetcher for Once {
        fn get(&self, _: &str, _: fetch::Ask, _: &str) -> Result<fetch::Reply, String> {
            self.retries.fetch_add(1, Ordering::SeqCst);
            Err("expired link".into())
        }
        fn document(
            &self,
            url: &str,
            ask: fetch::Ask,
            cookie: &str,
            post: Option<(&str, fetch::Body<'_>)>,
            stopped: &dyn Fn() -> bool,
            navigation: &mut fetch::Navigation<'_>,
        ) -> Result<fetch::Reply, String> {
            if url.ends_with("/form") {
                let form = b"<form method=post action=/once.bin>\
                    <input type=hidden name=x value=y><input type=submit></form>";
                return Ok(fetch::Reply {
                    status: 200,
                    headers: vec![("content-type".into(), "text/html".into())],
                    body: form.to_vec(),
                    ..fetch::Reply::default()
                });
            }
            if self.calls.fetch_add(1, Ordering::SeqCst) != 0 {
                return Err("expired link".into());
            }
            let large_pdf = url.ends_with("/large.pdf");
            let corrupt = self.corrupt;
            let (form, cancel, pdf) = (self.form, self.cancel, self.pdf || large_pdf);
            assert_eq!(form, post.is_some());
            let size = if self.pdf { 18 << 20 } else { SIZE };
            navigation.request(url, ask, cookie, post, stopped, &|_, _| {
                let (client, peer) = UnixStream::pair()?;
                std::thread::spawn(move || serve(peer, form, cancel, corrupt, pdf, size));
                Ok(client)
            })
        }
    }
    for (expire_parked, leave_early) in [(false, true), (false, false), (true, false)] {
        let one = Arc::new(Once {
            calls: AtomicUsize::new(0),
            retries: AtomicUsize::new(0),
            pdf: false,
            form: false,
            cancel: false,
            corrupt: false,
        });
        let mut a = app_over(one.clone());
        a.open_tab(
            td_url::address("https://example.org/large.pdf").unwrap(),
            false,
            crate::app::Chooser::Page,
        );
        wait(&mut a, |app| {
            one.calls.load(Ordering::SeqCst) > 0 && !app.background_busy()
        });
        assert_eq!(a.workers.load(Ordering::SeqCst), 1);
        let mut buffer = [0; td_url::MAX_URL];
        assert!(a.session_row(1, &mut buffer).is_none());
        let later = Instant::now() + std::time::Duration::from_secs(61);
        if expire_parked {
            a.expire_behind(later);
            assert_eq!(a.workers.load(Ordering::SeqCst), 0);
            a.clear_behind();
        } else if !leave_early {
            a.workers.fetch_add(MAX_WORKERS - 1, Ordering::SeqCst);
        }
        key(&mut a, "C-Tab");
        if leave_early {
            assert!(a.loading.is_some());
            key(&mut a, "C-Tab");
            key(&mut a, "C-Tab");
            settle(&mut a);
            assert_eq!(one.calls.load(Ordering::SeqCst), 1);
            assert!(a.status_text().contains("offer expired"));
            continue;
        }
        settle(&mut a);
        if expire_parked {
            assert!(a.status_text().contains("offer expired"));
            for _ in 0..2 {
                key(&mut a, "C-Tab");
                settle(&mut a);
                key(&mut a, "C-Tab");
                settle(&mut a);
                assert_eq!(one.calls.load(Ordering::SeqCst), 1);
                assert!(a.status_text().contains("offer expired"));
                assert!(a.session_row(a.tabs.active(), &mut buffer).is_none());
            }
        } else {
            assert!(a.current.doc.holds());
            assert!(
                a.current.doc.held().unwrap().as_slice().len()
                    <= fetch::MAX_DOCUMENT as usize + CHUNK
            );
            assert_eq!(
                a.workers.fetch_sub(MAX_WORKERS - 1, Ordering::SeqCst),
                MAX_WORKERS
            );
            assert!(a.expire_offer(later));
            assert!(a
                .held_source()
                .unwrap_err()
                .contains("download offer expired"));
        }
        assert!(!a.current.doc.holds());
        assert_eq!(a.workers.load(Ordering::SeqCst), 0);
        assert_eq!(one.calls.load(Ordering::SeqCst), 1);
        assert_eq!(one.retries.load(Ordering::SeqCst), 0);
        a.go("example.org/form");
        if !expire_parked {
            // A picture can also leave the offer on an empty pane.
            a.make_room();
        }
        assert!(a.loading.is_some());
        key(&mut a, "Escape");
        settle(&mut a);
        idle(&a);
        assert_eq!(one.calls.load(Ordering::SeqCst), 1);
        key(&mut a, "C-u");
        assert!(a.status_text().contains("download offer expired"));
        if expire_parked {
            a.script = true;
            for chord in ["C-S-b", "C-S-j", "C-S-e", "Return"] {
                key(&mut a, chord);
                assert!(a.loading.is_none(), "{chord}");
            }
            assert_eq!(one.calls.load(Ordering::SeqCst), 1);
            key(&mut a, "F5");
            settle(&mut a);
            assert_eq!(one.calls.load(Ordering::SeqCst), 2);
        }
    }
    for (form, cancel, pdf, park, corrupt) in [
        (false, false, false, false, false),
        (true, false, false, false, false),
        (false, true, false, false, false),
        (false, false, true, false, false),
        (false, false, false, true, false),
        (true, false, false, true, false),
        (true, false, false, false, true),
    ] {
        let temp = home();
        let one = Arc::new(Once {
            calls: AtomicUsize::new(0),
            retries: AtomicUsize::new(0),
            pdf,
            form,
            cancel,
            corrupt,
        });
        let mut a = app_over(one.clone());
        a.home = Some(temp.to_path_buf());
        if form {
            typed(&mut a, "example.org/form");
            key(&mut a, "Tab");
            key(&mut a, "Return");
            settle(&mut a);
        } else {
            typed(&mut a, "example.org/once.bin");
        }
        assert!(
            a.current.doc.holds(),
            "form={form} cancel={cancel} calls={} frame={}",
            one.calls.load(Ordering::SeqCst),
            framed_text(&mut a)
        );
        assert!(downloaded(&temp).is_empty());
        if form && !corrupt {
            assert!(a.current.doc.held().unwrap().as_slice().len() <= CHUNK);
        }
        if pdf {
            assert!(a.current.doc.pdf);
            assert_eq!(a.current.doc.held().unwrap().as_slice().len(), 18 << 20);
            continue;
        }
        if park && form {
            key(&mut a, "F5");
            assert!(a.prompted());
            assert!(a.expire_offer(Instant::now() + std::time::Duration::from_secs(61)));
            assert!(a.prompted());
            assert!(!a.current.doc.holds());
            assert_eq!(one.calls.load(Ordering::SeqCst), 1);
            continue;
        }
        if park {
            let parked = a.park(true).unwrap();
            assert!(!parked.kept.as_ref().unwrap().page.doc.holds());
            continue;
        }
        key(&mut a, "C-s");
        // Confirmation can precede the worker taking the socket.
        a.expire_offer(Instant::now() + std::time::Duration::from_secs(61));
        assert!(!a.status_text().contains("offer expired"));
        if cancel {
            wait(&mut a, |app| {
                app.saving
                    .iter()
                    .any(|s| (1..usize::MAX).contains(&s.state.written.load(Ordering::SeqCst)))
            });
            key(&mut a, "Escape");
            a.poll(0);
            idle(&a);
            assert!(downloaded(&temp).is_empty());
        } else if corrupt {
            let said = save_done(&mut a);
            assert!(said.contains("not saved"), "{said}");
            assert!(downloaded(&temp).is_empty());
        } else {
            let said = save_done(&mut a);
            assert!(said.contains("saved 104857600 bytes"), "{said}");
            let mut file = std::fs::File::open(temp.join("Downloads/once.bin")).unwrap();
            assert_eq!(file.metadata().unwrap().len(), SIZE as u64);
            let mut block = vec![0; CHUNK];
            for i in 0..SIZE / CHUNK {
                file.read_exact(&mut block).unwrap();
                assert!(block.iter().all(|v| *v == i as u8));
            }
        }
        assert_eq!(one.calls.load(Ordering::SeqCst), 1);
        assert_eq!(one.retries.load(Ordering::SeqCst), 0);
        assert!(!a.current.doc.holds());
        assert_eq!(a.workers.load(Ordering::SeqCst), 0);
        key(&mut a, "C-s");
        if form {
            assert!(a.saving.is_none());
        }
        save_done(&mut a);
        assert_eq!(one.retries.load(Ordering::SeqCst), usize::from(!form));
        assert_eq!(one.calls.load(Ordering::SeqCst), 1);
    }
}
