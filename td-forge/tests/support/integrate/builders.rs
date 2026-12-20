use super::*;

#[test]
#[ignore = "requires host Git"]
fn versioned_capacity_survives_restart() {
    let (mut f, _) = start("sha1", "branch");
    assert_eq!(f.run(&["builders", "repo"]), "");
    for (name, prior, priority, limit) in [
        ("../host", "0", "2", "1"),
        ("a", "1", "0", "1"),
        ("a", "0", "65536", "1"),
        ("a", "0", "2", "17"),
        ("a", "0", "02", "1"),
    ] {
        f.reject(&["set-builder", "repo", name, prior, priority, limit]);
    }
    f.race(&["set-builder", "repo", "notebook", "0", "20", "1"]);
    f.run(&["set-builder", "repo", "desktop", "0", "65535", "16"]);
    f.race(&["set-builder", "repo", "notebook", "1", "0", "0"]);
    f.db.restart();
    assert_eq!(
        f.run(&["builder-log", "repo", "notebook"]),
        "1 20 1 operator\n2 0 0 operator\n"
    );
    assert_eq!(
        f.run(&["builder-log", "repo", "notebook", "1"]),
        "2 0 0 operator\n"
    );
    assert_eq!(
        f.run(&["builders", "repo"]),
        "desktop 1 65535 16 operator\nnotebook 2 0 0 operator\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn bounded_roster_and_change_pages() {
    Fixture::new("sha1").reject(&["set-builder", "repo", "a", "0", "1", "1"]);
    let (f, _) = start("sha1", "branch");
    for invalid in ["", &"x".repeat(65)] {
        f.reject(&["set-builder", "repo", invalid, "0", "1", "1"]);
    }
    let enroll = |i| {
        f.command(&["set-builder", "repo", &format!("host{i}"), "0", "1", "1"])
            .spawn()
            .unwrap()
    };
    let pair = [enroll(0), enroll(1)];
    for mut child in pair {
        assert!(child.wait().unwrap().success());
    }
    for i in 2..64 {
        assert!(enroll(i).wait().unwrap().success());
    }
    f.reject(&["set-builder", "repo", "overflow", "0", "1", "1"]);
    let unknown = f
        .command(&["set-builder", "repo", "missing", "1", "1", "1"])
        .output()
        .unwrap();
    assert!(
        !unknown.status.success() && String::from_utf8_lossy(&unknown.stderr).contains("Stale")
    );
    for i in 1..=64 {
        f.run(&["set-builder", "repo", "host1", &i.to_string(), "9", "0"]);
    }
    assert_eq!(f.run(&["builders", "repo"]).lines().count(), 64);
    assert_eq!(f.run(&["builder-log", "repo", "host1"]).lines().count(), 64);
    assert_eq!(
        f.run(&["builder-log", "repo", "host1", "64"]),
        "65 9 0 operator\n"
    );
}
