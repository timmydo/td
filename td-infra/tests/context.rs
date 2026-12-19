//! The saved current selection cannot redirect a named command.
#![allow(clippy::unwrap_used)]
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;

const PROD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json");
const TEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/rehearsal.example.json");

struct Registry(td_fs::TempDir);

impl Registry {
    fn new() -> Self {
        Self(td_fs::TempDir::new("infra-context").unwrap())
    }
    fn call(&self, args: &[&str], ok: bool) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_td-infra"))
            .env_clear()
            .env("TD_INFRA_HOME", self.0.join("state"))
            .env("TD_INFRA_NET", "/does/not/exist")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok, "{args:?} {output:?}");
        if ok {
            String::from_utf8(output.stdout).unwrap()
        } else {
            assert!(output.stdout.is_empty(), "{output:?}");
            String::from_utf8(output.stderr).unwrap()
        }
    }
}

#[test]
fn selections_are_explicit_or_local_and_production_needs_an_explicit_target() {
    let r = Registry::new();
    r.call(&["context", "create", "test", TEST], true);
    r.call(&["context", "create", "prod", PROD], true);
    assert_eq!(r.call(&["context", "list"], true).lines().count(), 2);
    r.call(&["context", "show"], false);
    r.call(&["context", "use", "test"], true);
    let user = "ops@example.org";
    let plan = r.call(&["--context", "test", "plan", "bootstrap", user], true);
    assert_eq!(plan.lines().count(), 4);
    assert!(plan.contains("user:ops@example.org"));
    assert!(plan.contains("td_forge_compute_forge_test"));
    assert!(!plan.contains(".delete"));
    r.call(&["plan", "bootstrap", user], false);
    r.call(&["apply", "bootstrap", "/missing", user], false);
    let before = r.call(&["plan", "forge"], true);
    assert!(before.contains("git-forge-1"));
    assert!(!before.contains("api.cloudflare.com"));
    assert!(r
        .call(&["--context", "prod", "plan", "forge"], true)
        .contains("api.cloudflare.com"));
    assert_eq!(before, r.call(&["plan", "forge"], true));
    r.call(&["context", "use", "prod"], true);
    assert!(r
        .call(&["context", "show"], true)
        .contains("\"context\":\"prod\""));
    for action in [
        &["apply", "forge"][..],
        &["apply", "forge", "publish", "203.0.113.4"],
        &["apply", "forge", "snapshot", "copy"],
        &["apply", "forge", "schedule", "14"],
    ] {
        assert!(r.call(action, false).contains("require --context"));
    }
    assert!(r
        .call(&["--context", "prod", "apply", "forge"], false)
        .contains("credential"));
    r.call(&["--context", "missing", "plan", "forge"], false);
    r.call(
        &[
            "cloud",
            PROD,
            "--apply",
            "/bin/false",
            "/dev/null",
            "provision",
        ],
        false,
    );
}

#[test]
fn private_registry_rejects_aliases_overlap_and_replaced_configuration() {
    let r = Registry::new();
    for id in [
        "",
        "..",
        "t/demo",
        "/test",
        "prod.json",
        "-opt",
        "Caps",
        "test\n",
    ] {
        r.call(&["context", "create", id, PROD], false);
    }
    let temp = r.0.join("input");
    let file = temp.to_str().unwrap();
    let original = fs::read_to_string(TEST).unwrap();
    fs::write(
        file,
        original.replace("forge-test-001", r"forge-test-\u003001"),
    )
    .unwrap();
    r.call(&["context", "create", "test", file], true);
    fs::remove_file(file).unwrap();
    assert!(r
        .call(&["--context", "test", "plan", "forge"], true)
        .contains("forge-test-001"));
    r.call(&["context", "create", "test", PROD], false);
    fs::create_dir(r.0.join("state/.create-interrupted")).unwrap();
    assert_eq!(r.call(&["context", "list"], true).lines().count(), 1);
    let separate = original.replace("test-images", "more-images");
    for extra in [
        separate.replace("forge-test", "forge-test-backup"),
        separate
            .replace("forge-test@", "other-test@")
            .replace("\"namespace\": \"forge-test\"", "\"namespace\": \"forge\""),
        separate
            .replace("forge-test", "other-test")
            .replace("other-test@", "forge-test@"),
        original.replace("forge-test", "other-test"),
        original
            .replace("test-images", "more-images")
            .replace("forge-test@", "other-test@"),
        original
            .replace("test-images", "more-images")
            .replace("forge-test", "forge-test-backup-copy"),
    ] {
        fs::write(file, extra).unwrap();
        assert!(r
            .call(&["context", "create", "another", file], false)
            .contains("already registered"));
    }
    r.call(&["context", "create", "prod", PROD], true);
    fs::write(
        file,
        fs::read_to_string(PROD)
            .unwrap()
            .replace("td-example", "other-example"),
    )
    .unwrap();
    assert!(r
        .call(&["context", "create", "another", file], false)
        .contains("already registered"));
    let stored = r.0.join("state/test/context.json");
    fs::remove_file(&stored).unwrap();
    symlink(PROD, &stored).unwrap();
    r.call(&["--context", "test", "plan", "forge"], false);
    fs::remove_file(&stored).unwrap();
    fs::write(&stored, original).unwrap();
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
    r.call(&["context", "use", "test"], false);
}

#[test]
fn locked_or_untrusted_state_is_refused() {
    let r = Registry::new();
    r.call(&["context", "create", "test", TEST], true);
    let dir = r.0.join("state/test");
    let lock = fs::File::open(&dir).unwrap();
    lock.try_lock().unwrap();
    assert!(r
        .call(&["--context", "test", "status", "forge"], false)
        .contains("busy"));
    lock.unlock().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    r.call(&["context", "show", "test"], false);
    r.call(&["context", "use", "test"], false);
}

#[test]
fn transport_and_credentials_are_separate_and_bound_to_the_context() {
    let r = Registry::new();
    r.call(&["context", "create", "prod", PROD], true);
    let dir = r.0.join("state/prod");
    let token = dir.join("gcp.token");
    let cf = dir.join("cloudflare.token");
    fs::write(&token, b"private").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let publish = [
        "--context",
        "prod",
        "apply",
        "forge",
        "publish",
        "198.51.100.45",
    ];
    for error in [
        "missing credential",
        "private regular file",
        "private regular file",
    ] {
        assert!(r.call(&publish, false).contains(error));
        match fs::symlink_metadata(&cf) {
            Ok(_) => {
                fs::remove_file(&cf).unwrap();
                symlink(&token, &cf).unwrap();
            }
            Err(_) => fs::hard_link(&token, &cf).unwrap(),
        }
    }
    let out = Command::new(env!("CARGO_BIN_EXE_td-infra"))
        .env("TD_INFRA_HOME", r.0.join("state"))
        .env("TD_INFRA_NET", "untrusted")
        .args(["--context", "prod", "status", "forge"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("absolute TD_INFRA_NET"));
}

#[test]
fn reject_reserved_role_names_before_any_authorization() {
    let r = Registry::new();
    let path = r.0.join("profile");
    fs::write(
        &path,
        fs::read_to_string(TEST)
            .unwrap()
            .replace("forge-test@", "forge-withcond-test@"),
    )
    .unwrap();
    r.call(&["context", "create", "test", path.to_str().unwrap()], true);
    for command in [
        &["--context", "test", "plan", "bootstrap", "ops@example.org"][..],
        &[
            "--context",
            "test",
            "apply",
            "bootstrap",
            "/missing",
            "ops@example.org",
        ],
    ] {
        assert!(r.call(command, false).contains("reserved IAM"));
    }
}

#[test]
fn require_an_explicit_rehearsal_before_operator_sign_in() {
    let r = Registry::new();
    r.call(&["context", "create", "prod", PROD], true);
    r.call(&["context", "create", "test", TEST], true);
    r.call(&["context", "use", "test"], true);
    assert!(r
        .call(&["inventory", "forge", "/missing"], false)
        .contains("--context"));
    assert!(r
        .call(
            &["--context", "prod", "inventory", "forge", "/missing"],
            false
        )
        .contains("rehearsal"));
    let digest = "c".repeat(64);
    assert!(r
        .call(
            &[
                "--context",
                "prod",
                "apply",
                "forge",
                "teardown",
                "/missing",
                &digest
            ],
            false
        )
        .contains("rehearsal"));
    assert!(r
        .call(
            &[
                "--context",
                "test",
                "apply",
                "forge",
                "teardown",
                "/missing",
                "short"
            ],
            false
        )
        .contains("SHA-256"));
    assert!(r
        .call(
            &[
                "--context",
                "test",
                "apply",
                "forge",
                "teardown",
                "/missing",
                &digest
            ],
            false
        )
        .contains("desktop OAuth"));
}

#[test]
fn one_private_production_vm_with_local_workers_fits_the_monthly_plan() {
    let registry = Registry::new();
    let profile = concat!(env!("CARGO_MANIFEST_DIR"), "/production.example.json");
    let budget = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/production-budget.example.json"
    );
    registry.call(&["context", "create", "trial", TEST], true);
    registry.call(&["context", "create", "production", profile], true);
    registry.call(&["context", "use", "trial"], true);
    let estimate = registry.call(
        &["--context", "production", "plan", "forge", "budget", budget],
        true,
    );
    assert_eq!(
        estimate,
        registry.call(&["plan", profile, "budget", budget], true)
    );
    assert!(estimate.contains("\"total_cents\":9071"), "{estimate}");
    assert!(estimate.contains("\"within_limit\":true"));
    let resources = registry.call(&["--context", "production", "plan", "forge"], true);
    let private = resources
        .lines()
        .filter(|r| r.contains("\"phase\":\"provision\""))
        .collect::<Vec<_>>();
    assert_eq!(
        private
            .iter()
            .filter(|r| r.contains("\"machineType\""))
            .count(),
        1
    );
    assert!(!private
        .iter()
        .any(|r| r.contains("\"443\"") || r.contains("api.cloudflare.com")));
    assert!(resources.contains("code.tdlinux.org"));

    let path = registry.0.join("cost");
    let cost = fs::read_to_string(budget).unwrap();
    let change = |from: &str, to: &str, ok: bool| {
        assert!(cost.contains(from));
        fs::write(&path, cost.replace(from, to)).unwrap();
        registry.call(&["plan", profile, "budget", path.to_str().unwrap()], ok)
    };
    for (from, to) in [
        ("10000", "9071"),
        ("egress_gib\": 100", "egress_gib\": 200"),
        ("snapshot_gib\": 50", "snapshot_gib\": 500"),
    ] {
        let log = change(from, to, true);
        assert!(log.contains("\"within_limit\":false"), "{log}");
    }
    for (from, to) in [
        ("gcp", "other"),
        ("e2-standard-2", "e2-medium"),
        ("us-central1", "us-west2"),
        ("70000", "0"),
        ("70000", "0.1"),
        ("70000", "4294967296"),
        ("137", "-1"),
        ("{", "{\"more\":1,"),
        ("{", "{\"limit_cents\":1,"),
    ] {
        change(from, to, false);
    }
}

fn private_profile(r: &Registry) -> std::path::PathBuf {
    let profile = r.0.join("private.json");
    let raw = fs::read_to_string(PROD).unwrap();
    let (head, rest) = raw.split_once("\"dns\"").unwrap();
    let (_, tail) = rest.split_once("},").unwrap();
    fs::write(
        &profile,
        format!("{head}{tail}").replace("td-example", r"td-ex\u0061mple"),
    )
    .unwrap();
    profile
}

const ZONE: &str = "1234567890abcdef1234567890abcdef";

#[test]
fn attach_dns_once_without_redirecting_the_private_deployment() {
    let r = Registry::new();
    let profile = private_profile(&r);
    r.call(
        &["context", "create", "prod", profile.to_str().unwrap()],
        true,
    );
    r.call(&["context", "create", "test", TEST], true);
    r.call(&["context", "use", "test"], true);
    let plan = ["--context", "prod", "plan", "forge"];
    let before = r.call(&plan, true);
    assert!(!before.contains("api.cloudflare.com"));
    let attach = ["context", "attach-dns", "prod", "cloudflare", ZONE];
    r.call(
        &["context", "attach-dns", "test", "cloudflare", ZONE],
        false,
    );
    r.call(&["context", "attach-dns", "prod", "other", ZONE], false);
    for bad in [
        "",
        "00000000000000000000000000000000",
        "a123",
        "1234567890abcdef1234567890abcde\"",
        "1234567890abcdef1234567890abcdeF",
    ] {
        r.call(&["context", "attach-dns", "prod", "cloudflare", bad], false);
    }
    for path in ["state/prod", "state"] {
        let lock = fs::File::open(r.0.join(path)).unwrap();
        lock.try_lock_shared().unwrap();
        assert!(r.call(&attach, false).contains("busy"));
        // Unlock rather than drop: a child another test forks before its
        // exec shares this open file description and its lock.
        lock.unlock().unwrap();
    }
    let stored = r.0.join("state/prod/context.json");
    assert_eq!(fs::read(&stored).unwrap(), fs::read(profile).unwrap());
    assert!(r.call(&attach, true).contains("\"dns\":true"));
    let after = r.call(&plan, true);
    assert!(after.contains(&format!("api.cloudflare.com/client/v4/zones/{ZONE}/")));
    for resource in before.lines().skip(1) {
        assert!(after.lines().any(|line| line == resource));
    }
    assert!(r
        .call(&["context", "show"], true)
        .contains("\"context\":\"test\""));
    assert!(r.call(&attach, false).contains("without DNS"));
    assert_eq!(r.call(&plan, true), after);
    assert_eq!(
        fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn dns_attachment_refuses_overlapping_review_names() {
    let r = Registry::new();
    let profile = private_profile(&r);
    r.call(
        &["context", "create", "private", profile.to_str().unwrap()],
        true,
    );
    let other = r.0.join("other");
    fs::write(
        &other,
        fs::read_to_string(PROD)
            .unwrap()
            .replace("td-example", "another-project"),
    )
    .unwrap();
    r.call(
        &["context", "create", "other", other.to_str().unwrap()],
        true,
    );
    let err = r.call(
        &["context", "attach-dns", "private", "cloudflare", ZONE],
        false,
    );
    assert!(err.contains("already registered"));
    assert_eq!(
        fs::read(r.0.join("state/private/context.json")).unwrap(),
        fs::read(profile).unwrap()
    );
}
