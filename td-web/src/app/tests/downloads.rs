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
fn download_progress_counts_only_written_bytes() {
    let temp = home();
    let directory = File::open(temp.join("Downloads")).unwrap();
    let body = vec![42; 143701];
    let mut totals = Vec::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    save::store_progress(&admission, &directory, "progress.bin", &body, |n| {
        totals.push(n)
    })
    .unwrap();
    assert_eq!(totals, [0, 65536, 131072, body.len()]);
    assert_eq!(
        std::fs::read(temp.join("Downloads/progress.bin")).unwrap(),
        body
    );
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
