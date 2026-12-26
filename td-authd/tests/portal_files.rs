#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;

#[test]
fn only_hidden_directories_receive_a_cover() {
    let temp = crate::test_temp::TempDir::new("portal-home").unwrap();
    let path = temp.path();
    fs::create_dir(path.join("Documents")).unwrap();
    fs::create_dir(path.join(".ssh")).unwrap();
    fs::create_dir(path.join(".data files")).unwrap();
    fs::write(path.join(".profile"), "file").unwrap();
    std::os::unix::fs::symlink(".ssh", path.join(".link")).unwrap();
    let home = File::open(path).unwrap();
    let mut found = Vec::new();
    dot_directories(&home, |fd| {
        found.push(fd.metadata().unwrap().ino());
        Ok(())
    })
    .unwrap();
    assert_eq!(found.len(), 2);
    for name in [".ssh", ".data files"] {
        assert!(found.contains(&fs::metadata(path.join(name)).unwrap().ino()));
    }
    assert!(dot_directories(&home, |_| Err("refused".into())).is_err());
    for bad in [
        "",
        ".",
        "..",
        "Docs",
        ".dot/non-dot",
        ".bad\r",
        ".bad\u{a0}",
    ] {
        assert!(!cover_name(bad), "{bad:?}");
    }
    for name in [".ssh", ".a b", ".a\t", ".a\n", ".a\\b"] {
        assert!(cover_name(name), "{name:?}");
    }
}

#[test]
fn a_home_with_too_many_covers_is_refused() {
    let temp = crate::test_temp::TempDir::new("portal-many").unwrap();
    let home = File::open(temp.path()).unwrap();
    let most = COVER_BYTES / cover_bytes(".0000");
    assert!(most > 900);
    assert!(COVER_BYTES / cover_bytes(&"x".repeat(255)) > 256);
    for n in 0..most {
        fs::create_dir(temp.path().join(format!(".{n:04}"))).unwrap();
    }
    let mut covered = 0;
    let counted = |_: &File| {
        covered += 1;
        Ok(())
    };
    assert!(dot_directories(&home, counted).is_ok());
    assert_eq!(covered, most);
    fs::create_dir(temp.path().join(".more")).unwrap();
    let refused = dot_directories(&home, |_| Ok(())).unwrap_err();
    assert!(refused.contains("hidden folders"), "{refused}");
}

#[test]
fn mount_lookup_is_exact_and_rejects_ambiguous_stacks() {
    let line = format!("42 1 0:1 / {VIEW} ro,nosuid,nodev,noexec - btrfs /dev/vda rw\n");
    assert_eq!(
        mount_options_from(&line).unwrap().as_deref(),
        Some("ro,nosuid,nodev,noexec")
    );
    assert!(mount_options_from(&format!("{line}{line}")).is_err());
    assert_eq!(
        mount_options_from(&line.replace(VIEW, &format!("{VIEW}/nested"))).unwrap(),
        None
    );
    assert_eq!(
        mount_options_from(&line.replace(VIEW, &format!("{VIEW}-other"))).unwrap(),
        None
    );
    assert!(mount_options_from("malformed\n").is_err());
    assert!(mount_options_from(&format!("42 1 0:1 / {VIEW} - btrfs /dev/vda rw\n")).is_err());
}

#[test]
fn directory_checks_reject_redirects_wrong_owners_and_other_writers() {
    let root = std::env::temp_dir().join(format!(
        "td-portal-grant-directory-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let owner = fs::metadata(&root).unwrap().uid();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    // A test identity's primary GID need not equal its UID.
    let group = fs::metadata(&root).unwrap().gid();
    assert_eq!(directory(&root, owner, true).is_ok(), group == owner);
    assert!(directory(&root, owner.wrapping_add(1), true).is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(directory(&root, owner, true).is_err());
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let link = root.with_extension("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    assert!(directory(&link, owner, false).is_err());
    fs::remove_file(link).unwrap();
    fs::remove_dir(root).unwrap();
}

/// The portal's Downloads view follows Firefox's grant row alone: another
/// account's Downloads, another of Firefox's directories, or no table row
/// leaves FileChooser with nothing to serve.
#[test]
fn the_portal_downloads_view_needs_firefoxs_downloads_row() {
    use crate::workload_grants::Table;
    let table = |rows: &str| Table::parse(&format!("td-grants-v1\n{rows}")).unwrap();
    assert!(downloads_granted(&Table::seeded()));
    assert!(downloads_granted(&table(
        "application\tfirefox\tdirectory\tro\tDownloads\n"
    )));
    for revoked in [
        "",
        "application\tfirefox\tdirectory\trw\tDocuments\n",
        "application\tfirefox\tdirectory\trw\tDownloads/inbox\n",
        "application\tmail\tdirectory\trw\tDownloads\n",
        "sandbox\tfirefox\tdirectory\trw\tDownloads\n",
        "workspace\tfirefox\tdirectory\trw\tDownloads\n",
    ] {
        assert!(!downloads_granted(&table(revoked)), "{revoked:?}");
    }
}

/// Firefox's handoff view is always prepared; td-pdf-view's only once the
/// image declares `pdf`, and an undeclared name in the table never is.
#[test]
fn a_handoff_view_is_prepared_for_firefox_and_each_declared_handler() {
    let views = |registry: &[&str]| {
        let registry: Vec<String> = registry.iter().map(|name| name.to_string()).collect();
        prepared(&registry)
            .map(|(_, _, view)| *view)
            .collect::<Vec<_>>()
    };
    assert_eq!(views(&[]), ["/var/td-portal-files/1000/Opened"]);
    assert_eq!(
        views(&["mail", "firefox"]),
        ["/var/td-portal-files/1000/Opened"]
    );
    assert_eq!(
        views(&["pdf"]),
        [
            "/var/td-portal-files/1000/Opened",
            "/var/td-portal-files/1000/Opened-pdf"
        ]
    );
}

/// One handler's failure leaves the others still prepared or released,
/// and the first failure is the answer.
#[test]
fn every_handoff_view_is_tried_and_the_first_failure_returned() {
    let mut tried = Vec::new();
    let result = each(HANDOFFS, |&(application, _, _)| {
        tried.push(application);
        Err(format!("{application} failed"))
    });
    assert_eq!(tried, ["firefox", "pdf"]);
    assert_eq!(result.unwrap_err(), "firefox failed");
    assert!(each(HANDOFFS, |_| Ok(())).is_ok());
}
