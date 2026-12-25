//! A mail profile's checks, its offline plan and its context.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use std::fs;
use std::process::Command;
use td_json::Json;

const EXAMPLE: &str = include_str!("../mail.example.json");
const BUDGET: &str = include_str!("../mail-budget.example.json");
const SUBSCRIPTION: &str = "00000000-0000-0000-0000-000000000000";
const USER: &str = "11111111-2222-3333-4444-555555555555";

struct Cli(td_fs::TempDir);

impl Cli {
    fn new() -> Self {
        Self(td_fs::TempDir::new("infra-mail").unwrap())
    }
    fn file(&self, name: &str, text: &str) -> String {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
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
        String::from_utf8(if ok { output.stdout } else { output.stderr }).unwrap()
    }
}

fn rows(text: &str) -> Vec<Json> {
    text.lines().map(|l| td_json::parse(l).unwrap()).collect()
}

fn text<'a>(row: &'a Json, key: &str) -> &'a str {
    row.get(key).unwrap().as_str().unwrap()
}

#[test]
fn the_plan_stays_in_one_resource_group() {
    let cli = Cli::new();
    let profile = cli.file("mail.json", EXAMPLE);
    let plan = cli.call(&["plan", &profile], true);
    let mut lines = rows(&plan);
    let header = lines.remove(0);
    assert_eq!(text(&header, "group"), "td-infra-mail");
    assert_eq!(text(&header, "requires"), "mail-001.vhd");
    cli.call(&["context", "create", "mx", &profile], true);
    assert_eq!(cli.call(&["--context", "mx", "plan", "mail"], true), plan);
    let boot = cli.call(&["--context", "mx", "plan", "bootstrap", USER], true);
    lines.splice(0..0, rows(&boot));
    assert_eq!(
        lines
            .iter()
            .map(|r| (text(r, "phase"), text(r, "kind")))
            .collect::<Vec<_>>(),
        [
            ("bootstrap", "resource-group"),
            ("bootstrap", "data-disk"),
            ("bootstrap", "data-disk-lock"),
            ("bootstrap", "daily-account-role"),
            ("upload", "upload-disk"),
            ("upload", "image"),
            ("provision", "security-group"),
            ("provision", "network"),
            ("provision", "address"),
            ("provision", "interface"),
            ("provision", "machine"),
        ]
    );
    let base = format!("https://management.azure.com/subscriptions/{SUBSCRIPTION}/");
    for row in &lines {
        let url = text(row, "create");
        assert_eq!(url, text(row, "read"));
        let path = url.strip_prefix(&base).unwrap();
        let group = path
            .strip_prefix("resourceGroups/")
            .or_else(|| path.strip_prefix("resourcegroups/"))
            .unwrap();
        assert!(
            group.starts_with("td-infra-mail/") || group.starts_with("td-infra-mail?"),
            "{url}"
        );
        assert!(url.contains("?api-version=20"));
        assert!(row.get("body").unwrap().as_object().is_some());
    }
}

#[test]
fn the_machine_keeps_its_data_and_only_ssh_is_restricted() {
    let cli = Cli::new();
    let profile = cli.file("mail.json", EXAMPLE);
    let lines = rows(&cli.call(&["plan", &profile], true));
    let body = |kind: &str| {
        lines
            .iter()
            .find(|r| r.get("kind").and_then(|k| k.as_str()) == Some(kind))
            .and_then(|r| r.get("body")?.get("properties"))
            .unwrap()
    };
    let machine = body("machine");
    let storage = machine.get("storageProfile").unwrap();
    let [data] = storage.get("dataDisks").unwrap().as_array().unwrap() else {
        panic!()
    };
    let nics = machine.get("networkProfile").unwrap();
    let [nic] = nics.get("networkInterfaces").unwrap().as_array().unwrap() else {
        panic!()
    };
    for attached in [
        data,
        storage.get("osDisk").unwrap(),
        nic.get("properties").unwrap(),
    ] {
        assert_eq!(text(attached, "deleteOption"), "Detach");
    }
    assert_eq!(text(data, "createOption"), "Attach");
    assert_eq!(text(data, "caching"), "None");
    let security = machine.get("securityProfile").unwrap();
    assert_eq!(text(security, "securityType"), "Standard");

    let rules = body("security-group").get("securityRules").unwrap();
    let mut open = Vec::new();
    for rule in rules.as_array().unwrap() {
        let r = rule.get("properties").unwrap();
        let ports: Vec<&str> = match r.get("destinationPortRanges") {
            Some(list) => list
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap())
                .collect(),
            None => vec![text(r, "destinationPortRange")],
        };
        let sources: Vec<&str> = match r.get("sourceAddressPrefixes") {
            Some(list) => list
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap())
                .collect(),
            None => vec![text(r, "sourceAddressPrefix")],
        };
        open.push((text(r, "direction"), text(r, "access"), sources, ports));
    }
    assert_eq!(
        open,
        [
            ("Inbound", "Allow", vec!["*"], vec!["25", "80", "443"]),
            (
                "Inbound",
                "Allow",
                vec!["192.0.2.42/32", "198.51.100.7/32"],
                vec!["22"]
            ),
            ("Outbound", "Deny", vec!["*"], vec!["25"]),
        ]
    );
}

#[test]
fn a_role_assignment_has_one_name_per_group_and_account() {
    let cli = Cli::new();
    let one = cli.file("one.json", EXAMPLE);
    let two = cli.file(
        "two.json",
        &EXAMPLE
            .replace(r#""namespace": "mail""#, r#""namespace": "mail2""#)
            .replace("mail-001", "mail2-001")
            .replace("mx.example.org", "mx2.example.org"),
    );
    cli.call(&["context", "create", "one", &one], true);
    cli.call(&["context", "create", "two", &two], true);
    let name = |context: &str, user: &str| {
        let plan = cli.call(&["--context", context, "plan", "bootstrap", user], true);
        let row = rows(&plan).pop().unwrap();
        let url = text(&row, "create").to_string();
        let (_, name) = url.split_once("/roleAssignments/").unwrap();
        name.split_once('?').unwrap().0.to_string()
    };
    let first = name("one", USER);
    assert_eq!(first, name("one", USER));
    assert_ne!(first, name("two", USER));
    assert_ne!(first, name("one", SUBSCRIPTION));
    assert_eq!(first.len(), 36);
    assert_eq!(first.as_bytes().get(14), Some(&b'8'));
    for bad in ["", "daily@example.org", &USER.replace('1', "A")] {
        cli.call(&["--context", "one", "plan", "bootstrap", bad], false);
    }
    cli.call(&["context", "use", "one"], true);
    cli.call(&["plan", "bootstrap", USER], false);
}

#[test]
fn unusable_profiles_are_refused() {
    let cli = Cli::new();
    let widest = r#""1.0.0.0/8","2.0.0.0/8","3.0.0.0/8","4.0.0.0/8","5.0.0.0/8","6.0.0.0/8","7.0.0.0/8","8.0.0.0/8""#;
    let sources = r#""192.0.2.42/32", "198.51.100.7/32""#;
    let full = cli.file("full.json", &EXAMPLE.replace(sources, widest));
    cli.call(&["plan", &full], true);
    for (old, new) in [
        ("\"azure\",", "\"gcp\","),
        ("\"azure\",", "\"aws\","),
        ("production", "test"),
        ("production", "rehearsal"),
        ("\"namespace\": \"mail\"", "\"namespace\": \"-mail\""),
        ("\"namespace\": \"mail\"", "\"namespace\": \"other\""),
        ("00000000-0000", "0000000-00000"),
        ("00000000-0000", "0000000A-0000"),
        ("eastus2", "East US 2"),
        ("eastus2", "eastus2/x"),
        ("Standard_B2als_v2", "e2-standard-2"),
        ("Standard_B2als_v2", "Standard_B2als v2"),
        ("mail-001", "mail"),
        ("mail-001", "mail-001.vhd"),
        ("128", "31"),
        ("128", "4096"),
        ("128", "128.5"),
        ("mx.example.org", "mx"),
        ("mx.example.org", "MX.example.org"),
        (sources, ""),
        (sources, "\"0.0.0.0/0\""),
        (sources, "\"192.0.2.42/24\""),
        (sources, "\"192.0.2.42/32\",\"192.0.2.42/32\""),
        (sources, &format!("{widest},\"9.0.0.0/8\"")),
        ("ssh-ed25519 ", "ssh-rsa "),
        ("AAAA\"", "AAAA name\""),
        ("\"disk_gib\"", "\"swap\": 1, \"disk_gib\""),
        (
            "\"provider\"",
            "\"dns\": {\"provider\":\"cloudflare\",\"zone\":\"00000000000000000000000000000001\"}, \"provider\"",
        ),
    ] {
        assert!(EXAMPLE.contains(old), "{old}");
        let bad = cli.file("bad.json", &EXAMPLE.replace(old, new));
        cli.call(&["plan", &bad], false);
    }
    let trial = EXAMPLE
        .replace("production", "rehearsal")
        .replace("example.org", "example.invalid");
    cli.call(&["plan", &cli.file("trial.json", &trial)], true);
}

#[test]
fn a_context_holds_one_kind_of_deployment() {
    let cli = Cli::new();
    let mail = cli.file("mail.json", EXAMPLE);
    let forge = concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json");
    cli.call(&["context", "create", "mx", &mail], true);
    cli.call(&["context", "create", "code", forge], true);
    let shown = cli.call(&["context", "show", "mx"], true);
    assert_eq!(text(&rows(&shown)[0], "provider"), "azure");
    assert_eq!(cli.call(&["context", "list"], true).lines().count(), 2);
    // The same host, or the same group, cannot be registered twice.
    let other_group = EXAMPLE
        .replace(r#""namespace": "mail""#, r#""namespace": "mail2""#)
        .replace("mail-001", "mail2-001");
    let other_host = EXAMPLE.replace("mx.example.org", "mx2.example.org");
    for text in [&other_group, &other_host] {
        let path = cli.file("again.json", text);
        cli.call(&["context", "create", "again", &path], false);
    }
    for words in [
        &["--context", "mx", "plan", "forge"][..],
        &["--context", "mx", "status", "forge"],
        &["--context", "mx", "agent"],
        &["--context", "mx", "inventory", "forge", "--session"],
        &["--context", "mx", "operator-status"],
        &["--context", "code", "plan", "mail"],
        &["context", "set-review", "mx", "code.example.org"],
        &[
            "context",
            "attach-dns",
            "mx",
            "cloudflare",
            "00000000000000000000000000000001",
        ],
        &["context", "set-image", "code", "forge-002"],
        &["context", "set-image", "mx", "other-002"],
    ] {
        cli.call(words, false);
    }
    let old = cli.call(&["--context", "mx", "plan", "mail"], true);
    cli.call(&["context", "set-image", "mx", "mail-002"], true);
    let new = cli.call(&["--context", "mx", "plan", "mail"], true);
    assert_eq!(new, old.replace("mail-001", "mail-002"));
    // A forge command still finds its own context beside a mail one.
    cli.call(&["--context", "code", "plan", "forge"], true);
}

#[test]
fn the_monthly_estimate_is_offline_and_matches_the_profile() {
    let cli = Cli::new();
    let profile = cli.file("mail.json", EXAMPLE);
    let rates = cli.file("rates.json", BUDGET);
    let estimate = rows(&cli.call(&["plan", &profile, "budget", &rates], true)).remove(0);
    let number = |key| estimate.get(key).unwrap().as_u64().unwrap();
    // 744 hours at 0.0376 and at 0.005 dollars, each rounded up to a cent.
    assert_eq!(number("compute_cents"), 2798);
    assert_eq!(number("ipv4_cents"), 372);
    assert_eq!(
        number("total_cents"),
        2798 + 372 + 480 + 960 + 160 + 450 + 500
    );
    assert_eq!(estimate.get("within_limit"), Some(&Json::Bool(true)));
    let tight = cli.file("tight.json", &BUDGET.replace("6000", "5720"));
    assert!(cli
        .call(&["plan", &profile, "budget", &tight], true)
        .contains("\"within_limit\":false"));
    for (old, new) in [
        ("eastus2", "westus2"),
        ("B2als", "B2as"),
        ("37600", "0"),
        ("37600", "-1"),
    ] {
        let bad = cli.file("bad.json", &BUDGET.replace(old, new));
        cli.call(&["plan", &profile, "budget", &bad], false);
    }
}
