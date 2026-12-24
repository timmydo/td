#![allow(clippy::panic, clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use td_json::{json, parse, Json};

const BIN: &str = env!("CARGO_BIN_EXE_td-infra");
const PROFILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json");

#[test]
fn plan_is_deterministic_and_has_no_live_address() {
    let run = || Command::new(BIN).args(["plan", PROFILE]).output().unwrap();
    let first = run();
    assert!(first.status.success());
    assert_eq!(first.stdout, run().stdout);
    let rows: Vec<_> = std::str::from_utf8(&first.stdout)
        .unwrap()
        .lines()
        .map(|s| parse(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 12);
    assert!(rows[0]["upload"]
        .as_str()
        .unwrap()
        .ends_with("ifGenerationMatch=0"));
    assert_eq!(
        rows[1]["body"]["rawDisk"]["source"].as_str(),
        Some("https://storage.googleapis.com/td-example-private-images/forge-001.tar.gz")
    );
    assert_eq!(rows[2]["body"]["mtu"], json!(1500));
    assert_eq!(rows[5]["body"]["sourceRanges"], json!(["192.0.2.42/32"]));
    assert_eq!(rows[7]["body"]["disks"][0]["autoDelete"], json!(false));
    assert_eq!(rows[7]["body"]["serviceAccounts"], json!([]));
    let policy = "https://compute.googleapis.com/compute/v1/projects/td-example/regions/us-central1/resourcePolicies/forge-daily";
    let disk = "https://compute.googleapis.com/compute/v1/projects/td-example/zones/us-central1-a/disks/forge";
    assert_eq!(rows[8]["read"], json!(policy));
    assert_eq!(rows[9]["read"], json!(disk));
    assert_eq!(
        rows[9]["create"],
        json!(format!("{disk}/addResourcePolicies"))
    );
    assert_eq!(rows[9]["body"], json!({"resourcePolicies":[policy]}));
    for row in &rows[8..10] {
        assert_eq!(row["phase"], json!("schedule"));
    }
    let retention = &rows[8]["body"]["snapshotSchedulePolicy"]["retentionPolicy"];
    assert_eq!(
        retention,
        &json!({"maxRetentionDays":14,"onSourceDiskDelete":"KEEP_AUTO_SNAPSHOTS"})
    );
    assert_eq!(
        rows[10]["body"]["allowed"][0]["ports"],
        json!(["80", "443"])
    );
    for row in &rows[11..] {
        assert_eq!(row["body"]["content"], json!("$ADDRESS"));
        assert_eq!(row["body"]["proxied"], json!(false));
    }
}

#[test]
fn strict_profile_refusals_emit_no_partial_plan() {
    let dir = td_fs::TempDir::new("infra-invalid").unwrap();
    let spec = dir.join("profile");
    let original = std::fs::read_to_string(PROFILE).unwrap();
    for (from, to) in [
        ("production", "rehearsal"),
        ("production", "staging"),
        ("@td-example.", "@wrong-project."),
        ("forge-001", "other-001"),
        ("cloudflare", "other"),
        ("gcp", "other"),
        ("code.tdlinux.org", "code.nottdlinux.org"),
        ("code.tdlinux.org", "tdlinux.org"),
        ("us-central1-a", "us-central1-az"),
        ("192.0.2.42/32", "0.0.0.0/0"),
        ("192.0.2.42/32", "192.0.2.42/24"),
        ("td-example-private-images", "bad/bucket"),
        ("100", "2.0"),
        ("forge-001", "a\\\"b"),
        ("{", "{\"name\":\"bad\","),
        ("{", "{\"unexpected\":false,"),
    ] {
        std::fs::write(&spec, original.replace(from, to)).unwrap();
        let out = Command::new(BIN).arg("plan").arg(&spec).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{to}");
    }
}

#[derive(Default)]
struct Fake {
    data: BTreeMap<String, Json>,
    regional: bool,
    image_id: Option<&'static str>,
    creates: Vec<String>,
    op_reply: Option<Json>,
    deny: Option<&'static str>,
    reads: Vec<String>,
    lose_reply: Option<&'static str>,
    snapshots: Option<Json>,
    receipt: Option<Json>,
    stderr: String,
}

/// Google's local form of the time HOURS before now.
fn ago(hours: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let local = td_civil::format_rfc3339_utc(now - hours * 3600 - 8 * 3600);
    format!("{}.123-08:00", local.strip_suffix('Z').unwrap())
}

fn copy(name: &str, hours: i64) -> Json {
    json!({"name":name,"id":"13","status":"READY","creationTimestamp":ago(hours),"sourceDiskId":"12","sourceSnapshotSchedulePolicyId":"97","autoCreated":true})
}

impl Fake {
    fn run(&mut self, args: &[&str], success: bool) {
        let mut child = Command::new(BIN)
            .args(["exchange", PROFILE])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut verified = false;
        self.receipt = None;
        let mut operation = None;
        let mut running = false;
        let mut image_op = false;
        let image_reply = |status: &str| json!({"status":200,"body":{"status":status,"name":"operation-1","operationType":"insert","targetLink":"https://www.googleapis.com/compute/v1/projects/td-example/global/images/forge-001","targetId":"11"}});
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let request = parse(&line.unwrap()).unwrap();
            assert!(!verified);
            if request["type"] != json!("request") {
                verified = request["type"] == json!("verified");
                self.receipt = Some(request);
                continue;
            }
            assert_eq!(request["type"], json!("request"));
            let kind = request["kind"].as_str().unwrap();
            let url = request["url"].as_str().unwrap();
            let cf = matches!(kind, "review" | "zone");
            self.reads.push(kind.to_owned());
            if kind == "project-permissions" {
                assert_eq!(request["method"], json!("POST"));
                assert_eq!(url,"https://cloudresourcemanager.googleapis.com/v1/projects/td-example:testIamPermissions");
                let mut grants = request["body"].clone();
                assert!(grants["permissions"]
                    .as_arr()
                    .unwrap()
                    .contains(&json!("compute.instances.create")));
                for grant in [
                    "compute.disks.addResourcePolicies",
                    "compute.resourcePolicies.create",
                    "compute.resourcePolicies.get",
                    "compute.resourcePolicies.use",
                    "compute.snapshots.list",
                ] {
                    assert!(grants["permissions"]
                        .as_arr()
                        .unwrap()
                        .contains(&json!(grant)));
                }
                let withheld = match self.deny {
                    Some("project-permissions") => "compute.instances.setDeletionProtection",
                    Some("backup-permissions") => "compute.snapshots.list",
                    _ => "",
                };
                if !withheld.is_empty() {
                    let partial: Vec<_> = grants["permissions"]
                        .as_arr()
                        .unwrap()
                        .iter()
                        .filter(|grant| **grant != json!(withheld))
                        .cloned()
                        .collect();
                    grants = json!({"permissions":partial});
                }
                writeln!(input, "{}", json!({"status":200,"body":grants})).unwrap();
                continue;
            }
            if kind == "bucket-permissions" {
                assert_eq!(request["method"], json!("GET"));
                assert_eq!(url,"https://storage.googleapis.com/storage/v1/b/td-example-private-images/iam/testPermissions?permissions=storage.objects.create&permissions=storage.objects.get");
                let read = if self.deny == Some(kind) {
                    "storage.objects.create"
                } else {
                    "storage.objects.get"
                };
                writeln!(
                    input,
                    "{}",
                    json!({"status":200,"body":{"permissions":[read,"storage.objects.create"]}})
                )
                .unwrap();
                continue;
            }
            assert!(url.starts_with(if cf {
                "https://api.cloudflare.com/client/v4/zones/00000000000000000000000000000000"
            } else {
                "https://compute.googleapis.com/compute/v1/projects/td-example/"
            }));
            let mut stop = false;
            let reply = if request["method"] == json!("GET") {
                if kind == "compute-zone" {
                    assert!(url.ends_with("/zones/us-central1-a"));
                    let state = if self.deny == Some(kind) {
                        "DOWN"
                    } else {
                        "UP"
                    };
                    json!({"status":200,"body":{"name":"us-central1-a","status":state}})
                } else if kind == "machine-type" {
                    assert!(url.ends_with("/zones/us-central1-a/machineTypes/e2-standard-2"));
                    let zone = if self.deny == Some(kind) {
                        "us-central1-b"
                    } else {
                        "us-central1-a"
                    };
                    json!({"status":200,"body":{"name":"e2-standard-2","zone":zone}})
                } else if kind == "operation" {
                    assert_eq!(operation.as_deref(), Some(url));
                    if running {
                        running = false;
                        if image_op {
                            image_reply("RUNNING")
                        } else {
                            json!({"status":200,"body":{"status":"RUNNING","name":"operation-1"}})
                        }
                    } else {
                        operation = None;
                        self.op_reply.take().unwrap_or_else(|| {
                            if image_op {
                                image_reply("DONE")
                            } else {
                                json!({"status":200,"body":{"status":"DONE","name":"operation-1"}})
                            }
                        })
                    }
                } else if kind == "zone" {
                    json!({"status":200,"body":{"success":true,"result":{"name":"tdlinux.org","status":"active","id":"00000000000000000000000000000000"}}})
                } else if cf {
                    assert!(url.ends_with("?name.exact=code.tdlinux.org&per_page=5"));
                    let records: Vec<_> = self.data.get(kind).into_iter().cloned().collect();
                    json!({"status":200,"body":{"success":true,"result_info":{"total_count":records.len()},"result":records}})
                } else if kind == "daily-snapshots" {
                    assert!(url.ends_with("/projects/td-example/global/snapshots?orderBy=creationTimestamp%20desc&maxResults=100&fields=nextPageToken,items(name,id,status,creationTimestamp,sourceDiskId,sourceSnapshotSchedulePolicyId,autoCreated)"));
                    self.snapshots
                        .clone()
                        .unwrap_or_else(|| json!({"status":200,"body":{}}))
                } else if let Some(row) = self.data.get(kind) {
                    assert!(url.ends_with(row["name"].as_str().unwrap()));
                    json!({"status":200,"body":row})
                } else {
                    json!({"status":404})
                }
            } else {
                assert_eq!(request["method"], json!("POST"));
                assert!(!self.data.contains_key(kind));
                let mut body = request["body"].clone();
                assert!(!body.to_string().contains("$ADDRESS"));
                match kind {
                    "image" => {
                        if self.regional {
                            body.insert("rawDisk", json!({"source":"","containerType":"TAR"}));
                            body.insert("sourceType", "RAW");
                        }
                        body.insert("id", self.image_id.unwrap_or("11"));
                        body.insert("diskSizeGb", "100");
                        body.insert("status", "READY");
                    }
                    "disk" => {
                        body.insert("id", "12");
                        body.insert("sourceImageId", "11");
                        body.insert("status", "READY");
                    }
                    "snapshot" => {
                        body.insert("id", "13");
                        body.insert("sourceDiskId", "12");
                        body.insert("status", "READY");
                    }
                    "recovery-disk" | "daily-disk" => {
                        body.insert("id", "14");
                        body.insert("sourceSnapshotId", "13");
                        body.insert("status", "READY");
                    }
                    "address" => {
                        if self.regional {
                            assert!(body.get("ipVersion").is_none());
                        }
                        body.insert("status", "RESERVED");
                        body.insert("address", "198.51.100.45");
                    }
                    "subnet" => {
                        if self.regional {
                            body.insert("gatewayAddress", "10.42.0.1");
                            body.insert("purpose", "PRIVATE");
                        } else {
                            body.insert("state", "READY");
                        }
                        body.insert("network","https://www.googleapis.com/compute/v1/projects/td-example/global/networks/forge");
                    }
                    "instance" => {
                        assert_eq!(
                            body["networkInterfaces"][0]["accessConfigs"][0]["natIP"],
                            json!("198.51.100.45")
                        );
                        let address = self.data.get_mut("address").unwrap();
                        address.insert("status", "IN_USE");
                        address.insert("users",json!(["https://www.googleapis.com/compute/v1/projects/td-example/zones/us-central1-a/instances/forge"]));
                        body.remove("serviceAccounts");
                        body.insert("status", "RUNNING");
                    }
                    "review" => {
                        assert_eq!(body["content"], json!("198.51.100.45"));
                    }
                    "schedule" => {
                        body.insert("id", "97");
                        body.insert("creationTimestamp", ago(1));
                        assert!(url.ends_with("/regions/us-central1/resourcePolicies"));
                        assert_eq!(
                            body["snapshotSchedulePolicy"]["schedule"]["dailySchedule"]
                                ["startTime"],
                            json!("04:00")
                        );
                        body.insert("status", "READY");
                        if self.deny == Some("disk-change") {
                            self.data.get_mut("disk").unwrap().insert("id", "718");
                        }
                    }
                    "attach-schedule" => {
                        assert!(
                            url.ends_with("/zones/us-central1-a/disks/forge/addResourcePolicies")
                        );
                        assert_eq!(body["resourcePolicies"],json!(["https://compute.googleapis.com/compute/v1/projects/td-example/regions/us-central1/resourcePolicies/forge-daily"]));
                        if self.deny != Some(kind) {
                            self.data
                                .get_mut("disk")
                                .unwrap()
                                .insert("resourcePolicies", body["resourcePolicies"].clone());
                        }
                    }
                    "network" | "web" | "ssh" => {}
                    other => panic!("{other}"),
                }
                self.data.insert(kind.into(), body);
                self.creates.push(kind.into());
                if self.lose_reply == Some(kind) {
                    stop = true;
                    self.lose_reply = None;
                }
                if cf {
                    json!({"status":200,"body":{"success":true}})
                } else {
                    let scope = if kind == "attach-schedule" {
                        url.split_once("/disks/").unwrap().0
                    } else {
                        url.rsplit_once('/').unwrap().0
                    };
                    assert!(operation
                        .replace(format!("{scope}/operations/operation-1"))
                        .is_none());
                    running = true;
                    image_op = kind == "image";
                    if image_op {
                        image_reply("PENDING")
                    } else {
                        json!({"status":200,"body":{"status":"PENDING","name":"operation-1","selfLink":"https://invalid.example"}})
                    }
                }
            };
            if stop {
                break;
            }
            writeln!(input, "{reply}").unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(verified, success);
        self.stderr = String::from_utf8(out.stderr).unwrap();
    }
}

#[test]
fn lost_replies_and_reruns_converge_without_duplicate_writes() {
    let mut cloud = Fake::default();
    cloud.run(&["status"], false);
    let provision = ["provision"];
    for step in ["image", "address", "instance"] {
        cloud.lose_reply = Some(step);
        cloud.run(&provision, false);
    }
    cloud.run(&provision, true);
    cloud.run(&["status"], true);
    cloud.run(&["publish", "198.51.100.46"], false);
    assert_eq!(cloud.creates.len(), 7);
    let publish = ["publish", "198.51.100.45"];
    cloud.lose_reply = Some("review");
    cloud.run(&publish, false);
    cloud.run(&publish, true);
    cloud.run(&publish, true);
    assert_eq!(cloud.creates.len(), 9);
    cloud
        .data
        .get_mut("review")
        .unwrap()
        .insert("proxied", true);
    cloud.run(&publish, false);
    cloud
        .data
        .get_mut("instance")
        .unwrap()
        .insert("serviceAccounts", json!([{"email":"unexpected"}]));
    cloud.run(&provision, false);
    assert_eq!(cloud.creates.len(), 9);
}

#[test]
fn recovery_creates_only_a_detached_disk_and_checks_snapshot_identity() {
    let mut cloud = Fake::default();
    let backup = ["snapshot", "daily"];
    let recover = ["recover", "daily"];
    cloud.run(&recover, false);
    cloud.run(&["snapshot", "../disk"], false);
    assert!(cloud.creates.is_empty());
    cloud.run(&["provision"], true);
    cloud.run(&backup, true);
    cloud.run(&backup, true);
    cloud.data.get_mut("disk").unwrap().insert("id", "100");
    cloud.run(&backup, false);
    cloud.data.remove("disk");
    cloud.lose_reply = Some("recovery-disk");
    cloud.run(&recover, false);
    cloud.run(&recover, true);
    cloud.run(&recover, true);
    for field in ["lastAttachTimestamp", "lastDetachTimestamp"] {
        cloud
            .data
            .get_mut("recovery-disk")
            .unwrap()
            .insert(field, "2026-12-17T01:00:00Z");
        cloud.run(&recover, false);
        cloud.data.get_mut("recovery-disk").unwrap().remove(field);
    }
    cloud
        .data
        .get_mut("recovery-disk")
        .unwrap()
        .insert("users", json!(["active"]));
    cloud.run(&recover, false);
    assert_eq!(cloud.creates.len(), 9);
}

#[test]
fn provisioning_never_restarts_a_fenced_publisher() {
    let mut cloud = Fake::default();
    cloud.run(&["provision"], true);
    cloud.run(&["publish", "198.51.100.45"], true);
    cloud.data.remove("instance");
    let address = cloud.data.get_mut("address").unwrap();
    address.insert("status", "RESERVED");
    address.remove("users");
    cloud.run(&["provision"], false);
    cloud.data.remove("web");
    cloud
        .data
        .get_mut("disk")
        .unwrap()
        .insert("lastAttachTimestamp", "2026-12-17T01:00:00Z");
    cloud.run(&["provision"], false);
    assert_eq!(cloud.creates.len(), 9);
}

#[test]
fn size_and_pending_network_resources_block_publication() {
    let mut cloud = Fake::default();
    cloud.run(&["provision"], true);
    for (kind,key,value) in [
        ("image","diskSizeGb",json!("8")),
        ("subnet","state",json!("DRAINING")),
        ("address","status",json!("RESERVING")),
        ("address","users",json!(["https://www.googleapis.com/compute/v1/projects/td-example/zones/us-central1-a/instances/other"])),
    ]{
        let before=cloud.data.get_mut(kind).unwrap().insert(key,value).unwrap();
        cloud.run(&["publish","198.51.100.45"],false);
        cloud.data.get_mut(kind).unwrap().insert(key,before);
        assert_eq!(cloud.creates.len(),7);
    }
}

#[test]
fn review_name_limit() {
    let dir = td_fs::TempDir::new("infra-domain").unwrap();
    let spec = dir.join("profile");
    for size in [243, 244] {
        let mut p = parse(&std::fs::read_to_string(PROFILE).unwrap()).unwrap();
        let base = format!(
            "{}.{}.{}.tdlinux.org",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63)
        );
        let mut forge = p["forge"].clone();
        forge.insert(
            "review",
            format!("{}.{}", "x".repeat(size - base.len() - 1), base),
        );
        p.insert("forge", forge);
        std::fs::write(&spec, p.to_string()).unwrap();
        let out = Command::new(BIN).arg("plan").arg(&spec).output().unwrap();
        assert_eq!(out.status.success(), size == 243);
    }
}

#[test]
fn incomplete_or_failed_operations_stop_creation() {
    for reply in [
        json!({"status":200,"body":{"name":"other","status":"DONE"}}),
        json!({"status":200,"body":{"name":"operation-1","status":"DONE","error":{}}}),
        json!({"status":200,"body":{"name":"operation-1","status":"DONE","httpErrorStatusCode":409}}),
        json!({"status":200,"body":{"name":"operation-1","status":"UNKNOWN"}}),
        json!({"status":404,"body":{}}),
    ] {
        let mut reply = reply;
        if reply["status"] == json!(200) {
            let mut body = reply["body"].clone();
            body.insert("targetId", "11");
            body.insert("operationType", "insert");
            body.insert("targetLink", "projects/td-example/global/images/forge-001");
            reply.insert("body", body);
        }
        let mut cloud = Fake {
            op_reply: Some(reply),
            ..Fake::default()
        };
        cloud.run(&["provision"], false);
        assert_eq!(cloud.creates, ["image"]);
    }
}

#[test]
fn fresh_project_checks_require_all_grants_and_unused_names() {
    for deny in [
        "project-permissions",
        "bucket-permissions",
        "compute-zone",
        "machine-type",
    ] {
        let mut c = Fake {
            deny: Some(deny),
            ..Fake::default()
        };
        c.run(&["preflight", "dns"], false);
        assert_eq!(c.reads.last().unwrap(), deny);
        assert!(c.creates.is_empty());
    }
    let mut c = Fake {
        deny: Some("backup-permissions"),
        ..Fake::default()
    };
    c.run(&["preflight"], false);
    assert_eq!(c.reads, ["project-permissions"]);
    let mut c = Fake::default();
    c.data
        .insert("schedule".into(), json!({"name":"forge-daily"}));
    c.run(&["preflight"], false);
    assert!(c.reads.ends_with(&["schedule".to_owned()]));
    c.data.clear();
    c.run(&["preflight"], true);
    assert!(!c.reads.iter().any(|k| k == "zone"));
    c.run(&["preflight", "dns"], true);
    assert!(c.reads.ends_with(&["zone".to_owned(), "review".to_owned()]));
    c.data.insert("review".into(), json!({"type":"CNAME"}));
    c.run(&["preflight", "dns"], false);
    assert!(c.creates.is_empty());
    c.run(&["provision"], true);
    c.run(&["preflight"], false);
    assert_eq!(c.creates.len(), 7);
}

#[test]
fn schedule_is_its_own_step_and_idempotent_after_lost_replies() {
    let mut c = Fake::default();
    let add = ["schedule"];
    let inspect = ["schedule-status"];
    c.run(&["provision"], true);
    c.run(&inspect, false);
    c.run(&["schedule", "14"], false);
    assert_eq!(c.creates.len(), 7);
    for kind in ["schedule", "attach-schedule"] {
        c.lose_reply = Some(kind);
        c.run(&add, false);
    }
    c.run(&inspect, true);
    c.run(&add, true);
    assert_eq!(c.creates.len(), 9);
    c.data
        .get_mut("disk")
        .unwrap()
        .insert("resourcePolicies", json!(["unexpected"]));
    c.run(&add, false);
    c.run(&inspect, false);
    assert_eq!(c.creates.len(), 9);
}

#[test]
fn schedule_checks_disk_identity_and_attachment_readback() {
    for (failure, count) in [("disk-change", 8), ("attach-schedule", 9)] {
        let mut c = Fake {
            deny: Some(failure),
            ..Fake::default()
        };
        c.run(&["provision"], true);
        c.run(&["schedule"], false);
        assert_eq!(c.creates.len(), count);
    }
}

#[test]
fn restore_daily_identifies_disk_policy_and_snapshot_after_loss() {
    let mut c = Fake::default();
    c.data.insert("daily-snapshot".into(),json!({"name":"backup-auto","status":"READY","id":"13","sourceDiskId":"12","sourceSnapshotSchedulePolicyId":"97","autoCreated":true}));
    for args in [
        ["backup-auto", "14", "12", "97"],
        ["backup-auto", "13", "14", "97"],
        ["backup-auto", "13", "12", "96"],
        ["bad/name", "13", "12", "97"],
    ] {
        c.run(
            &["recover-daily", args[0], args[1], args[2], args[3]],
            false,
        );
    }
    assert!(c.creates.is_empty());
    let restore = ["recover-daily", "backup-auto", "13", "12", "97"];
    c.lose_reply = Some("daily-disk");
    c.run(&restore, false);
    c.run(&restore, true);
    c.data
        .get_mut("daily-disk")
        .unwrap()
        .insert("lastDetachTimestamp", "then");
    c.run(&restore, false);
    assert_eq!(c.creates, ["daily-disk"]);
}

#[test]
fn schedule_rejects_a_storage_override_before_and_after_attachment() {
    let mut c = Fake::default();
    c.run(&["provision"], true);
    c.run(&["schedule"], true);
    c.data
        .get_mut("schedule")
        .unwrap()
        .get_mut("snapshotSchedulePolicy")
        .unwrap()
        .insert("snapshotProperties", json!({"storageLocations":["eu"]}));
    c.run(&["schedule-status"], false);
    c.data.get_mut("disk").unwrap().remove("resourcePolicies");
    c.data.remove("attach-schedule");
    c.run(&["schedule"], false);
    assert_eq!(c.creates.len(), 9);
}

#[test]
fn rehearsal_never_emits_publication_requests() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/rehearsal.example.json");
    let plan = Command::new(BIN).args(["plan", file]).output().unwrap();
    assert!(plan.status.success());
    let plan = std::str::from_utf8(&plan.stdout).unwrap();
    assert_eq!(plan.lines().count(), 10);
    assert!(plan.contains("\"environment\":\"rehearsal\""));
    assert!(plan.contains("forge-test-daily"));
    assert!(!plan.contains("cloudflare"));
    assert!(!plan.contains("publish"));
    for action in [["publish", "203.0.113.7"], ["preflight", "dns"]] {
        let reply = Command::new(BIN)
            .args(["exchange", file])
            .args(action)
            .output()
            .unwrap();
        assert!(!reply.status.success());
        assert!(reply.stdout.is_empty());
    }
}

#[test]
fn regional_compute_readback_and_conflicts() {
    let mut c = Fake {
        regional: true,
        ..Fake::default()
    };
    c.run(&["provision"], true);
    c.run(&["status"], true);
    c.run(&["provision"], true);
    let original = c.data.clone();
    for (step, key, bad) in [
        (
            "image",
            "rawDisk",
            json!({"source":"https://storage.googleapis.com/other/forge-001.tar.gz","containerType":"TAR"}),
        ),
        ("image", "rawDisk", json!({"source":""})),
        ("image", "rawDisk", json!({"containerType":"TAR"})),
        ("image", "sourceDisk", json!("other")),
        ("image", "sourceDiskId", json!("13")),
        ("image", "sourceSnapshotId", json!("13")),
        ("image", "sourceImageId", json!("13")),
        ("image", "sourceType", json!("OTHER")),
        ("image", "description", json!("other")),
        ("subnet", "state", json!(null)),
        ("subnet", "purpose", json!("REGIONAL_MANAGED_PROXY")),
        ("subnet", "gatewayAddress", json!("10.42.1.1")),
        ("address", "ipVersion", json!("IPV6")),
        ("address", "address", json!("2001:db8::1")),
        ("disk", "sourceImageId", json!("97")),
    ] {
        c.data.get_mut(step).unwrap().insert(key, bad);
        c.run(&["provision"], false);
        c.data = original.clone();
    }
    assert_eq!(c.creates.len(), 7);
}

#[test]
fn imported_image_must_have_the_insert_target_identity() {
    let mut drift = Fake {
        image_id: Some("12"),
        ..Fake::default()
    };
    drift.run(&["provision"], false);
    assert_eq!(drift.creates, ["image"]);
    let url = "https://www.googleapis.com/compute/v1/projects/td-example/global/images/forge-001";
    for (link, id, op) in [
        (url, "12", "insert"),
        ("wrong", "11", "insert"),
        (url, "11", "delete"),
    ] {
        let mut c = Fake {
            op_reply: Some(
                json!({"status":200,"body":{"status":"DONE","name":"operation-1","operationType":op,"targetLink":link,"targetId":id}}),
            ),
            ..Fake::default()
        };
        c.run(&["provision"], false);
        assert_eq!(c.creates, ["image"]);
    }
}

fn scheduled() -> Fake {
    let mut c = Fake::default();
    c.run(&["provision"], true);
    c.run(&["schedule"], true);
    assert_eq!(c.creates.len(), 9);
    c
}

/// `status` still reports the machine, so its exit does not change; the
/// command for the backup alone fails.
fn backup(c: &mut Fake, state: &str) -> Json {
    let healthy = matches!(state, "current" | "pending");
    c.run(&["status"], true);
    let receipt = c.receipt.take().unwrap();
    assert_eq!(receipt["address"], json!("198.51.100.45"));
    let found = receipt["backup"].clone();
    assert_eq!(found["state"], json!(state), "{found}");
    assert_eq!(found.get("warning").is_none(), healthy);
    let line = format!("WARNING, daily backup {state}: ");
    assert_eq!(c.stderr.contains(&line), !healthy, "{}", c.stderr);
    c.run(&["schedule-status"], healthy);
    let alone = c.receipt.take().unwrap();
    assert_eq!(alone["backup"], found);
    assert_eq!(
        alone["type"],
        json!(if healthy { "verified" } else { "alert" })
    );
    assert!(c.creates.len() <= 9);
    found
}

#[test]
fn status_reports_the_age_of_the_newest_daily_copy() {
    let mut c = Fake::default();
    c.run(&["provision"], true);
    backup(&mut c, "missing");
    c.run(&["schedule"], true);
    let found = backup(&mut c, "pending");
    assert!(found.get("newest").is_none());

    let mut manual = copy("manual", 0);
    manual.remove("autoCreated");
    let mut other_disk = copy("other-disk", 0);
    other_disk.insert("sourceDiskId", "18");
    let mut other_policy = copy("other-policy", 0);
    other_policy.insert("sourceSnapshotSchedulePolicyId", "98");
    let mut failed = copy("failed", 0);
    failed.insert("status", "FAILED");
    let mut rows = vec![manual, other_disk, other_policy, failed];
    let list = |rows: &[Json]| Some(json!({"status":200,"body":{"items":rows.to_vec()}}));
    c.snapshots = list(&rows);
    backup(&mut c, "pending");
    // The order of the reply is not trusted.
    rows.push(copy("forge-old", 71));
    rows.push(copy("forge-new", 47));
    c.snapshots = list(&rows);
    let found = backup(&mut c, "current");
    assert_eq!(
        found,
        json!({"state":"current","retention_days":14,"disk_id":"12","policy_id":"97","newest":{"name":"forge-new","id":"13","age_hours":47}})
    );
    rows.pop();
    rows.push(copy("forge-new", 49));
    c.snapshots = list(&rows);
    let found = backup(&mut c, "stale");
    assert_eq!(found["newest"]["age_hours"], json!(49));
    c.snapshots = None;
    c.data
        .get_mut("schedule")
        .unwrap()
        .insert("creationTimestamp", ago(49));
    backup(&mut c, "stale");
    assert_eq!(c.creates.len(), 9);
}

#[test]
fn schedule_drift_is_reported_and_never_repaired() {
    for (kind, key, bad, state) in [
        (
            "schedule",
            "snapshotSchedulePolicy",
            json!({"schedule":{"dailySchedule":{"daysInCycle":1,"startTime":"04:00"}},"retentionPolicy":{"maxRetentionDays":7,"onSourceDiskDelete":"KEEP_AUTO_SNAPSHOTS"}}),
            "drift",
        ),
        ("schedule", "status", json!("INVALID"), "drift"),
        ("disk", "resourcePolicies", json!(["other"]), "drift"),
        ("disk", "resourcePolicies", json!([]), "missing"),
    ] {
        let mut c = scheduled();
        c.snapshots = Some(json!({"status":200,"body":{"items":[copy("forge-new", 5)]}}));
        backup(&mut c, "current");
        c.data.get_mut(kind).unwrap().insert(key, bad);
        backup(&mut c, state);
        if state == "drift" {
            c.run(&["schedule"], false);
        }
        assert_eq!(c.creates.len(), 9);
    }
}

#[test]
fn unusable_snapshot_answers_are_unknown_and_never_current() {
    let mut c = scheduled();
    let good = copy("forge-new", 5);
    let mut replies = vec![
        json!({"status":403,"body":{}}),
        json!({"status":404}),
        json!({"status":200,"body":null}),
        json!({"status":200,"body":[]}),
        json!({"status":200,"body":{"items":{}}}),
        json!({"status":200,"body":{"items":[null]}}),
        json!({"status":200,"body":{"items":[good.clone(), 123]}}),
        json!({"status":200,"body":{"items":vec![good.clone(); 101]}}),
        json!({"status":200,"body":{"items":[],"nextPageToken":"more"}}),
    ];
    for (key, bad) in [
        ("name", json!("bad\"name")),
        ("id", json!("0")),
        ("id", json!(13)),
        ("status", json!("NEW")),
        ("autoCreated", json!("true")),
        ("sourceDiskId", json!("x")),
        ("creationTimestamp", json!(ago(-1))),
        ("creationTimestamp", json!("2026-12-17")),
        ("creationTimestamp", json!("2026-13-17T01:00:00Z")),
        ("creationTimestamp", json!(" 2026-12-17T01:00:00Z")),
        ("creationTimestamp", json!(null)),
    ] {
        let mut row = good.clone();
        row.insert(key, bad);
        replies.push(json!({"status":200,"body":{"items":[row]}}));
    }
    // An older row is held to the same form as the newest.
    let mut older = copy("forge-old", 29);
    older.insert("id", "0");
    replies.push(json!({"status":200,"body":{"items":[good.clone(), older]}}));
    for reply in replies {
        c.snapshots = Some(reply);
        backup(&mut c, "unknown");
    }
    c.snapshots = Some(json!({"status":200,"body":{"items":vec![good; 100]}}));
    backup(&mut c, "current");
}

/// Google expires the copies. No request here can replace a disk, detach a
/// policy or touch a snapshot.
#[test]
fn scheduling_only_inserts_a_policy_and_attaches_it() {
    let mut c = scheduled();
    let before = c.data.clone();
    c.run(&["schedule"], true);
    backup(&mut c, "pending");
    assert_eq!(c.creates[7..], ["schedule", "attach-schedule"]);
    assert_eq!(c.data, before);
    assert_eq!(
        before["disk"]["resourcePolicies"],
        before["attach-schedule"]["resourcePolicies"]
    );
}
