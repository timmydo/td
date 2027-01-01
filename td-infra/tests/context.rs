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

/// td's `/home` is a link to `/var/home`.
#[test]
fn the_default_registry_is_found_through_a_linked_home() {
    let r = Registry::new();
    let (real, link) = (r.0.join("real"), r.0.join("home"));
    fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    let run = |name: &str, value: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_td-infra"))
            .env_clear()
            .env(name, value)
            .args(["context", "create", "test", TEST])
            .output()
            .unwrap()
    };
    // A registry named in full is taken as it stands.
    let named = run("TD_INFRA_HOME", &link.join("state"));
    assert!(!named.status.success(), "{named:?}");
    let found = run("HOME", &link);
    assert!(found.status.success(), "{found:?}");
    assert!(real.join(".td-infra/test/context.json").exists());
    for odd in [".", "real", "/proc/self/../self/cwd", "/proc/self/cwd/"] {
        let refused = run("HOME", odd.as_ref());
        assert!(!refused.status.success(), "{refused:?}");
        let why = String::from_utf8(refused.stderr).unwrap();
        assert!(why.contains("absolute context home"), "{odd} {why}");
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
    assert_eq!(plan.lines().count(), 5);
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
        &["apply", "forge", "schedule"],
        &["enroll", "forge", "--apply", "default", "alpha", "operator"],
    ] {
        assert!(r.call(action, false).contains("require --context"));
    }
    let enroll = [
        "--context",
        "prod",
        "enroll",
        "forge",
        "default",
        "alpha",
        "operator",
    ];
    assert!(r
        .call(&enroll, true)
        .contains(r#""mode":"plan","command":"enroll""#));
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

/// Rewrites a registered context as a profile from before the forge's
/// public origin was removed.
fn retire(r: &Registry, name: &str, public: &str) -> std::path::PathBuf {
    let stored = r.0.join(format!("state/{name}/context.json"));
    let text = fs::read_to_string(&stored).unwrap().replace(
        "\"review\":",
        &format!("\"public\": \"{public}\",\n    \"review\":"),
    );
    fs::write(&stored, text).unwrap();
    stored
}

fn review_at(r: &Registry, host: &str) -> std::path::PathBuf {
    let base = r.0.join("base.json");
    fs::write(
        &base,
        fs::read_to_string(PROD)
            .unwrap()
            .replace("code.tdlinux.org", host),
    )
    .unwrap();
    base
}

#[test]
fn set_review_drops_the_public_origin_without_new_resources() {
    let r = Registry::new();
    let base = review_at(&r, "review.tdlinux.org");
    r.call(&["context", "create", "prod", base.to_str().unwrap()], true);
    r.call(&["context", "create", "test", TEST], true);
    let stored = retire(&r, "prod", "code.tdlinux.org");
    retire(&r, "test", "public.example.invalid");
    let plan = ["--context", "prod", "plan", "forge"];
    assert!(r
        .call(&plan, false)
        .contains("context set-review NAME HOST"));
    assert!(r.call(&["context", "list"], false).contains("set-review"));
    let legacy = fs::read(&stored).unwrap();
    for bad in [
        "Code.tdlinux.org",
        "code.example.org",
        "tdlinux.org",
        "code..tdlinux.org",
        "code.tdlinux.org\"",
    ] {
        r.call(&["context", "set-review", "prod", bad], false);
        assert_eq!(fs::read(&stored).unwrap(), legacy);
    }
    r.call(&["context", "set-review", "prod"], false);
    r.call(
        &["context", "set-review", "missing", "code.tdlinux.org"],
        false,
    );
    let set = ["context", "set-review", "prod", "code.tdlinux.org"];
    for path in ["state/prod", "state"] {
        let lock = fs::File::open(r.0.join(path)).unwrap();
        lock.try_lock_shared().unwrap();
        assert!(r.call(&set, false).contains("busy"));
        // Unlock rather than drop: see attach_dns above.
        lock.unlock().unwrap();
    }
    assert_eq!(fs::read(&stored).unwrap(), legacy);
    // The other retired context does not block this one.
    assert!(r.call(&set, true).contains("\"context\":\"prod\""));
    let text = fs::read_to_string(&stored).unwrap();
    assert!(!text.contains("public") && text.contains("\"review\":\"code.tdlinux.org\""));
    assert_eq!(
        fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let before = r.call(&["plan", base.to_str().unwrap()], true);
    let after = r.call(&plan, true);
    assert_eq!(before.lines().count(), after.lines().count());
    for line in before.lines() {
        let renamed = line.replace("review.tdlinux.org", "code.tdlinux.org");
        assert!(after.lines().any(|l| l == renamed), "{line}");
    }
    // Repeating it leaves the registration untouched.
    r.call(&set, true);
    assert_eq!(fs::read_to_string(&stored).unwrap(), text);
    r.call(
        &["context", "set-review", "test", "review.example.invalid"],
        true,
    );
    assert_eq!(r.call(&["context", "list"], true).lines().count(), 2);
    // A later rename goes through the same command.
    r.call(
        &["context", "set-review", "prod", "forge.tdlinux.org"],
        true,
    );
    assert!(r.call(&plan, true).contains("forge.tdlinux.org"));
}

#[test]
fn set_review_refuses_a_name_another_context_publishes() {
    let r = Registry::new();
    let base = review_at(&r, "review.tdlinux.org");
    r.call(&["context", "create", "prod", base.to_str().unwrap()], true);
    let other = r.0.join("other.json");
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
    let stored = retire(&r, "prod", "code.tdlinux.org");
    let legacy = fs::read(&stored).unwrap();
    let err = r.call(
        &["context", "set-review", "prod", "code.tdlinux.org"],
        false,
    );
    assert!(err.contains("already registered"));
    assert_eq!(fs::read(&stored).unwrap(), legacy);
}

#[test]
fn a_retired_context_still_holds_its_review_name() {
    let r = Registry::new();
    let base = review_at(&r, "review.tdlinux.org");
    r.call(&["context", "create", "prod", base.to_str().unwrap()], true);
    let other = r.0.join("other.json");
    fs::write(
        &other,
        fs::read_to_string(PROD)
            .unwrap()
            .replace("td-example", "another-project")
            .replace("code.tdlinux.org", "forge.tdlinux.org"),
    )
    .unwrap();
    r.call(
        &["context", "create", "other", other.to_str().unwrap()],
        true,
    );
    retire(&r, "prod", "code.tdlinux.org");
    let held = retire(&r, "other", "code.tdlinux.org");
    // Creation waits for both to be set.
    let err = r.call(&["context", "create", "test", TEST], false);
    assert!(err.contains("context set-review NAME HOST"), "{err}");
    // The unset context's name still conflicts.
    let take = ["context", "set-review", "prod", "forge.tdlinux.org"];
    assert!(r.call(&take, false).contains("already registered"));
    assert!(fs::read_to_string(&held).unwrap().contains("public"));
    r.call(&["context", "set-review", "other", "git.tdlinux.org"], true);
    r.call(&take, true);
    r.call(&["context", "create", "test", TEST], true);
}
