use super::*;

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
    let result = state.write(&mut Cancel(&state), &body, None, Some(body.len()));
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
        |file| state.write(file, b"whole", None, Some(5)),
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
    assert!(framed_text(&mut a).contains("saved 10 bytes"));
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert!(a.status_text().contains("list cleared"));
    key(&mut a, "C-s");
    wait(&mut a, |_| out(&gate) == 3);
    key(&mut a, "C-S-p");
    assert!(a.cancel_save());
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
fn a_large_attachment_is_saved_once_but_a_large_page_is_refused() {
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
    typed(&mut a, page);
    assert!(!a.current.doc.holds());
    assert!(framed_text(&mut a).contains("document exceeds 16 MiB"));
    assert_eq!(table.urls(), [file, page]);
    idle(&a);
}
