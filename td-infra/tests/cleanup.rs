//! The operator approves the observed identities, including partial deployments.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use td_json::{json, parse, Json};

const BIN: &str = env!("CARGO_BIN_EXE_td-infra");
const PROFILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/rehearsal.example.json");
const PROJECT: &str = "https://cloudresourcemanager.googleapis.com/v1/projects/git-forge-1";
const BUCKET: &str = "https://storage.googleapis.com/storage/v1/b/git-forge-1-test-images";
const VM:&str="https://compute.googleapis.com/compute/v1/projects/git-forge-1/zones/us-central1-a/instances/forge-test";
const DISK:&str="https://compute.googleapis.com/compute/v1/projects/git-forge-1/zones/us-central1-a/disks/forge-test";
const FILE: &str = "forge-test-001.tar.gz";

#[derive(Default, Clone)]
struct Cloud {
    items: BTreeMap<String, Json>,
    generation: Option<u64>,
    pending: Option<(String, Json)>,
    writes: Vec<String>,
    fault: &'static str,
}
impl Cloud {
    fn deployed() -> Self {
        let plan = Command::new(BIN).args(["plan", PROFILE]).output().unwrap();
        assert!(plan.status.success());
        let mut c = Self {
            generation: Some(77),
            ..Self::default()
        };
        for (i, line) in String::from_utf8(plan.stdout)
            .unwrap()
            .lines()
            .skip(1)
            .enumerate()
        {
            let r = parse(line).unwrap();
            if r["phase"] != json!("provision") {
                continue;
            }
            let mut item = r["body"].clone();
            item.insert("id", (i + 13).to_string());
            item.insert(
                "status",
                if r["kind"] == json!("instance") {
                    "TERMINATED"
                } else {
                    "READY"
                },
            );
            if matches!(r["kind"].as_str(), Some("disk" | "address")) {
                item.insert("users", json!([VM]));
            }
            c.items.insert(r["read"].as_str().unwrap().into(), item);
        }
        assert_eq!(c.items.len(), 7);
        c
    }

    fn get(&mut self, url: &str) -> Option<Json> {
        if let Some((path, mut op)) = self.pending.take() {
            assert_eq!(url, path);
            op.insert("status", "DONE");
            return Some(op);
        }
        if url == PROJECT {
            return Some(
                json!({"projectId":"git-forge-1","projectNumber":"456","lifecycleState":"ACTIVE"}),
            );
        }
        if url == BUCKET {
            let env = if self.fault == "bucket" {
                "production"
            } else {
                "rehearsal"
            };
            let versioned = self.fault == "versioned";
            return Some(
                json!({"versioning":{"enabled":versioned},"softDeletePolicy":{"retentionDurationSeconds":"604800"},"name":"git-forge-1-test-images","location":"US-CENTRAL1","projectNumber":"456","labels":{"td-forge":"forge-test","td-environment":env},"iamConfiguration":{"uniformBucketLevelAccess":{"enabled":true},"publicAccessPrevention":"enforced"}}),
            );
        }
        if url.contains("/o/forge-test-001.tar.gz?fields=") {
            return self.generation.map(|n|json!({"name":FILE,"generation":n.to_string(),"bucket":"git-forge-1-test-images"}));
        }
        if url.contains("/o?versions=true") {
            if self.fault == "versions" {
                return Some(
                    json!({"items":[{"name":FILE,"generation":"77"},{"name":FILE,"generation":"66"}]}),
                );
            }
            return Some(self.generation.map_or(
                json!({}),
                |n| json!({"items":[{"name":FILE,"generation":n.to_string()}]}),
            ));
        }
        if url.contains("/instantSnapshots?") {
            return Some(match self.fault {
                "instant" => {
                    json!({"items":[{"name":"saved","sourceDiskId":"18","sourceDisk":DISK}]})
                }
                "late-instant" if !self.items.contains_key(VM) => {
                    json!({"items":[{"name":"late","sourceDiskId":"18","sourceDisk":DISK}]})
                }
                "bad-instant" => json!({"items":[{"name":"unknown"}]}),
                "more-instant" => json!({"nextPageToken":"more"}),
                _ => json!({}),
            });
        }
        if url.contains("/global/snapshots?") {
            return Some(match self.fault {
                "snapshot" => {
                    json!({"items":[{"name":"some-snapshot","sourceDisk":DISK,"id":"99"}]})
                }
                "truncated" => json!({"nextPageToken":"untrusted"}),
                _ => json!({}),
            });
        }
        if url.contains("/disks?maxResults") {
            let mut rows = Vec::new();
            if let Some(d) = self.items.get(DISK) {
                rows.push(d.clone());
            }
            if self.fault == "restore" {
                rows.push(json!({"name":"forge-test-r-42","id":"301"}));
            }
            return Some(json!({"items":rows}));
        }
        if self.fault == "schedule" && url.ends_with("/resourcePolicies/forge-test-daily")
            || self.fault == "web" && url.ends_with("/firewalls/forge-test-web")
        {
            return Some(json!({}));
        }
        self.items.get(url).cloned()
    }

    fn respond(&mut self, r: &Json) -> Json {
        assert!(r.get("body").is_none());
        let method = r["method"].as_str().unwrap();
        let url = r["url"].as_str().unwrap();
        if method == "GET" {
            return self.get(url).map_or(
                json!({"status":404,"body":{}}),
                |v| json!({"status":200,"body":v}),
            );
        }
        assert!(self.pending.is_none());
        self.writes.push(url.to_owned());
        if url.starts_with(BUCKET) {
            assert_eq!(method, "DELETE");
            assert_eq!(url, format!("{BUCKET}/o/{FILE}?ifGenerationMatch=77"));
            assert!(self.items.is_empty());
            assert_eq!(self.generation.take(), Some(77));
            return json!({"status":204,"body":{}});
        }
        let (target, row) = if method == "POST" {
            assert_eq!(
                url,
                format!("{VM}/setDeletionProtection?deletionProtection=false")
            );
            let vm = self.items.get_mut(VM).unwrap();
            assert_eq!(vm["deletionProtection"], json!(true));
            vm.insert("deletionProtection", false);
            if self.fault == "replace" {
                vm.insert("id", "345");
            }
            (VM, vm.clone())
        } else {
            assert_eq!(method, "DELETE");
            let row = self.items.remove(url).unwrap();
            if url == VM {
                assert_eq!(row["deletionProtection"], json!(false));
                for value in self.items.values_mut() {
                    value.remove("users");
                }
            }
            (url, row)
        };
        let id = if self.fault == "wrong-op" {
            json!("314")
        } else {
            row["id"].clone()
        };
        let op =
            json!({"name":"operation-42","targetId":id,"targetLink":target,"status":"PENDING"});
        let scope = target.rsplitn(3, '/').last().unwrap();
        self.pending = Some((format!("{scope}/operations/operation-42"), op.clone()));
        json!({"status":200,"body":op})
    }

    fn run(&mut self, confirm: Option<&str>, ok: bool, cut: Option<usize>) -> Json {
        let mut cmd = Command::new(BIN);
        cmd.env_clear().args(["exchange", PROFILE]);
        if let Some(digest) = confirm {
            cmd.args(["teardown", digest]);
        } else {
            cmd.arg("inventory");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut result = None;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let r = parse(&line.unwrap()).unwrap();
            assert!(result.is_none());
            if r["type"] != json!("request") {
                result = Some(r);
                continue;
            }
            let response = self.respond(&r);
            if cut == Some(self.writes.len()) {
                self.pending = None;
                break;
            }
            writeln!(input, "{response}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.success(), ok, "{output:?}");
        assert_eq!(result.is_some(), ok);
        result.unwrap_or(Json::Null)
    }
    fn approve(&mut self) -> String {
        self.run(None, true, None)["confirm"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[test]
fn stopped_instance_and_partial_creations_require_exact_approval() {
    let mut c = Cloud::deployed();
    let approve = c.approve();
    assert_eq!(approve.len(), 64);
    assert!(c.writes.is_empty());
    assert_eq!(
        c.run(Some(&approve), true, None)["bootstrap_retained"],
        json!(true)
    );
    assert_eq!(c.writes.len(), 9);
    assert_eq!(c.run(None, true, None)["state"], json!("empty"));
    c.run(Some(&approve), false, None);
    for n in 1..=9 {
        let mut partial = Cloud::deployed();
        partial.run(Some(&approve), false, Some(n));
        partial.run(Some(&approve), false, None);
        assert_eq!(partial.writes.len(), n);
        if n != 9 {
            let next = partial.approve();
            partial.run(Some(&next), true, None);
        }
        assert_eq!(partial.writes, c.writes);
    }
}

#[test]
fn refuse_foreign_archives_disks_instances_and_ambiguous_replies() {
    let mut cloud = Cloud::deployed();
    let approved = cloud.approve();
    for fault in [
        "bucket",
        "instant",
        "bad-instant",
        "more-instant",
        "truncated",
        "versioned",
        "web",
        "schedule",
        "snapshot",
        "restore",
        "versions",
        "active",
        "other-disk",
        "extra-disk",
        "production",
        "replaced",
        "object",
    ] {
        let mut copy = cloud.clone();
        copy.fault = fault;
        let vm = copy.items.get_mut(VM).unwrap();
        match fault {
            "active" => {
                vm.insert("status", "RUNNING");
            }
            "extra-disk" => {
                vm.insert("disks", json!([{"autoDelete":true}]));
            }
            "production" => {
                vm.insert("description","td-infra production git-forge-1/forge-test forge-test-001 git-forge-1-test-images");
            }
            "replaced" => {
                vm.insert("id", "218");
            }
            "other-disk" => {
                copy.items.get_mut(DISK).unwrap().insert(
                    "users",
                    json!(["projects/other/zones/us-central1-a/instances/forge-test"]),
                );
            }
            "object" => copy.generation = Some(101),
            _ => (),
        }
        if matches!(
            fault,
            "instant" | "web" | "schedule" | "snapshot" | "restore" | "versions" | "active"
        ) {
            let report = copy.run(None, true, None);
            assert_eq!(report["state"], json!("blocked"));
            assert!(report.get("confirm").is_none());
        }
        copy.run(Some(&approved), false, None);
        assert!(copy.writes.is_empty(), "{fault}");
    }
    for fault in ["wrong-op", "replace"] {
        let mut copy = cloud.clone();
        copy.fault = fault;
        copy.run(Some(&approved), false, None);
        assert_eq!(copy.writes.len(), 1);
    }
    for op in ["inventory", "teardown"] {
        let mut cmd = Command::new(BIN);
        cmd.args([
            "exchange",
            concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
            op,
        ]);
        if op == "teardown" {
            cmd.arg(&approved);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
}

#[test]
fn verify_instant_snapshots_again_at_disk_deletion() {
    let mut cloud = Cloud::deployed();
    let approved = cloud.approve();
    cloud.fault = "late-instant";
    cloud.run(Some(&approved), false, None);
    assert!(cloud.items.contains_key(DISK));
    assert_eq!(cloud.writes.len(), 2);
}

#[test]
fn accept_documented_relative_user_references() {
    let mut cloud = Cloud::deployed();
    let relative = VM
        .strip_prefix("https://compute.googleapis.com/compute/v1/")
        .unwrap();
    cloud
        .items
        .get_mut(DISK)
        .unwrap()
        .insert("users", json!([relative]));
    let approved = cloud.approve();
    cloud.run(Some(&approved), true, None);
}
