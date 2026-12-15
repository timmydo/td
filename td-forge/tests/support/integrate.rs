use super::*;

#[test]
#[ignore = "requires host Git"]
fn protect_main_and_serialize_policy_replacements() {
    for format in ["sha1", "sha256"] {
        let mut f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        let suite = "a".repeat(64);
        assert_eq!(f.run(&["main-policy", "repo"]), "unprotected\n");
        let set = ["protect-main", "repo", &base, "0", "topic", &suite];
        f.reject(&[
            "protect-main",
            "repo",
            &"a".repeat(40),
            "0",
            "topic",
            &suite,
        ]);
        f.reject(&["protect-main", "repo", &base, "0", "bad", &suite]);
        f.reject(&["protect-main", "repo", &base, "0", "topic", &"0".repeat(64)]);
        f.reject(&["main-policy", "/dev/null"]);
        f.reject(&["protect-main", "/dev/null", &base, "0", "topic", &suite]);
        f.race(&set);
        f.reject(&set);
        let before = f.run(&["ref-log", "repo"]);
        f.git(&["commit", "--allow-empty", "-m", "update"]);
        f.git(&["bundle", "create", "new.bundle", MAIN]);
        let before_packs = packs(f.scratch.path());
        f.reject(&["update-refs", "repo", MAIN, &base, "new.bundle"]);
        assert_eq!(packs(f.scratch.path()), before_packs);
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.reject(&["update-refs", "repo", TOPIC, &base, "-", MAIN, &base, "-"]);
        f.db.restart();
        assert_eq!(
            f.run(&["main-policy", "repo"]),
            format!("1 topic {suite}\n")
        );
        assert_eq!(
            f.run(&["ref-log", "repo"]),
            format!("{before}2 {TOPIC} - {base}\n")
        );
        f.race(&["protect-main", "repo", &base, "1", "candidate", &suite]);
        assert_eq!(
            f.run(&["main-policy", "repo"]),
            format!("2 candidate {suite}\n")
        );
    }
}
