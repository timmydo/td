//! Drive the real control loop over pipes with disposable provider state.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use td_json::{json, parse, Json};

const PROJECT: &str = "https://cloudresourcemanager.googleapis.com/v1/projects/git-forge-1";
const ACCOUNT:&str="https://iam.googleapis.com/v1/projects/git-forge-1/serviceAccounts/forge-test@git-forge-1.iam.gserviceaccount.com";
const BUCKET: &str = "https://storage.googleapis.com/storage/v1/b/git-forge-1-test-images";
const USER: &str = "ops@example.org";
const PROFILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/rehearsal.example.json");
const BIN: &str = env!("CARGO_BIN_EXE_td-infra");

#[derive(Default, Clone)]
struct Cloud {
    resources: BTreeMap<String, Json>,
    enabled: bool,
    changes: usize,
    stale: bool,
    polls: usize,
    failed_activation: bool,
    invalid_operation: bool,
    account_lag: usize,
    account_reads: usize,
}
impl Cloud {
    fn request(&mut self, r: &Json) -> Json {
        let url = r["url"].as_str().unwrap();
        let method = r["method"].as_str().unwrap();
        let ok = |body: Json| json!({"status":200,"body":body});
        if url == PROJECT {
            assert_eq!(method, "GET");
            return ok(
                json!({"projectId":"git-forge-1","projectNumber":"2345","lifecycleState":"ACTIVE"}),
            );
        }
        if url
            == "https://serviceusage.googleapis.com/v1/operations/abc?fields=name,done,error(code)"
        {
            assert_eq!(method, "GET");
            self.polls += 1;
            if self.failed_activation {
                return ok(json!({"name":"operations/abc","done":true,"error":{"code":9}}));
            }
            self.enabled = self.polls > 1;
            return ok(json!({"name":"operations/abc","done":self.enabled}));
        }
        if let Some(path) =
            url.strip_prefix("https://serviceusage.googleapis.com/v1/projects/2345/services/")
        {
            assert_eq!(method, "GET");
            let path = path.strip_suffix("?fields=name,state").unwrap();
            let state = if self.enabled || path == "iam.googleapis.com" {
                "ENABLED"
            } else {
                "DISABLED"
            };
            let name = format!("projects/2345/services/{path}");
            return ok(json!({"state":state,"name":name}));
        }
        let get_account = format!("{ACCOUNT}:getIamPolicy?options.requestedPolicyVersion=3");
        let get_bucket = format!("{BUCKET}/iam?optionsRequestedPolicyVersion=3");
        let get_project = format!("{PROJECT}:getIamPolicy");
        if url == get_project || url == get_account || url == get_bucket {
            if url == get_project {
                assert_eq!(method, "POST");
                assert_eq!(r["body"], json!({"options":{"requestedPolicyVersion":3}}));
            } else {
                assert_eq!(method, if url == get_account { "POST" } else { "GET" });
                assert!(r.get("body").is_none());
            }
            let mut policy = json!({"etag":"ACAB"});
            if url == get_bucket {
                policy.insert("resourceId", "projects/_/buckets/git-forge-1-test-images");
                policy.insert("kind", "storage#policy");
            }
            return ok(self.resources.get(url).cloned().unwrap_or(policy));
        }
        if method == "GET" {
            if url == ACCOUNT && self.resources.contains_key(ACCOUNT) {
                self.account_reads += 1;
                if self.account_reads <= self.account_lag {
                    return json!({"status":404,"body":{}});
                }
            }
            return self
                .resources
                .get(url)
                .cloned()
                .map(ok)
                .unwrap_or_else(|| json!({"status":404,"body":{}}));
        }
        self.changes += 1;
        let body = &r["body"];
        if url.ends_with("/services:batchEnable") {
            assert_eq!(method, "POST");
            assert_eq!(
                body["serviceIds"],
                json!([
                    "iamcredentials.googleapis.com",
                    "storage.googleapis.com",
                    "compute.googleapis.com"
                ])
            );
            if self.invalid_operation {
                return ok(json!({"name":"operations/../untrusted"}));
            }
            return ok(json!({"name":"operations/abc"}));
        }
        let (path, result) = if url.ends_with("/serviceAccounts") {
            assert_eq!(body["accountId"], json!("forge-test"));
            let mut acct = body["serviceAccount"].clone();
            acct.insert("email", ACCOUNT.rsplit_once('/').unwrap().1);
            acct.insert("projectId", "git-forge-1");
            acct.insert("uniqueId", "1234567890");
            (ACCOUNT.to_string(), acct)
        } else if url.ends_with("/b?project=git-forge-1") {
            let mut bucket = body.clone();
            bucket.insert("projectNumber", "2345");
            bucket.insert("location", "US-CENTRAL1");
            (BUCKET.to_string(), bucket)
        } else if url.ends_with("/roles") {
            let id = body["roleId"].as_str().unwrap();
            let path = format!("{url}/{id}");
            let mut role = body["role"].clone();
            role.insert(
                "name",
                path.strip_prefix("https://iam.googleapis.com/v1/").unwrap(),
            );
            (path, role)
        } else {
            let (path, policy) = if url == format!("{BUCKET}/iam") {
                assert_eq!(method, "PUT");
                (get_bucket, body.clone())
            } else {
                assert_eq!(method, "POST");
                assert!(url.ends_with(":setIamPolicy"));
                let key = if url.starts_with(ACCOUNT) {
                    get_account
                } else {
                    get_project
                };
                (key, body["policy"].clone())
            };
            assert_eq!(policy["etag"], json!("ACAB"));
            // A grant keeps every binding that is already there.
            if let Some(old) = self.resources.get(&path) {
                let kept = policy["bindings"].as_arr().unwrap();
                assert!(old["bindings"].as_arr().unwrap().iter().all(|b| kept
                    .iter()
                    .any(|k| k["role"] == b["role"] && k["members"] == b["members"])));
                self.resources.remove(&path);
            }
            if self.stale {
                return ok(policy);
            }
            (path, policy)
        };
        assert!(self.resources.insert(path, result.clone()).is_none());
        ok(result)
    }

    fn run(&mut self, ok: bool, cut: Option<usize>) -> String {
        let mut child = Command::new(BIN)
            .env_clear()
            .args(["exchange", PROFILE, "bootstrap", USER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut verified = false;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let r = parse(&line.unwrap()).unwrap();
            assert!(!verified);
            if r["type"] == json!("verified") {
                assert_eq!(r["operator"], json!(USER));
                verified = true;
                continue;
            }
            let reply = self.request(&r);
            if cut == Some(self.changes) {
                if r["url"]
                    .as_str()
                    .unwrap()
                    .ends_with("/services:batchEnable")
                {
                    self.enabled = true;
                }
                break;
            }
            writeln!(input, "{reply}").unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.success(), ok, "{out:?}");
        assert_eq!(verified, ok);
        String::from_utf8(out.stderr).unwrap()
    }
}

#[test]
fn wait_for_account_visibility_without_repeating_creation() {
    let mut cloud = Cloud {
        account_lag: 4,
        ..Cloud::default()
    };
    cloud.run(true, None);
    assert_eq!(cloud.account_reads, 5);
    assert_eq!(cloud.changes, 11);
}

#[test]
fn missing_readback_stops_before_bucket_and_grants() {
    let mut cloud = Cloud {
        account_lag: 100,
        ..Cloud::default()
    };
    let why = cloud.run(false, None);
    assert!(why.contains("created IAM resource still missing"), "{why}");
    assert_eq!(cloud.account_reads, 9);
    assert_eq!(cloud.changes, 2);
    assert_eq!(cloud.resources.len(), 1);
}

#[test]
fn failed_or_invalid_activation_stops_before_account_creation() {
    for invalid_operation in [false, true] {
        let mut cloud = Cloud {
            failed_activation: true,
            invalid_operation,
            ..Cloud::default()
        };
        let why = cloud.run(false, None);
        assert!(
            why.contains(if invalid_operation {
                "invalid API activation operation"
            } else {
                "unexpected Google response"
            }),
            "{why}"
        );
        assert_eq!(cloud.polls, usize::from(!invalid_operation));
        assert_eq!(cloud.changes, 1);
        assert!(cloud.resources.is_empty());
    }
}

#[test]
fn refuse_unmarked_service_account_before_grants() {
    let mut cloud = Cloud::default();
    cloud.run(false, Some(2));
    cloud
        .resources
        .get_mut(ACCOUNT)
        .unwrap()
        .remove("description")
        .unwrap();
    let why = cloud.run(false, None);
    assert!(why.contains("service account description"), "{why}");
    assert_eq!(cloud.changes, 2);
}

#[test]
fn grants_are_narrow_and_bootstrap_resumes_after_each_lost_reply() {
    let mut cloud = Cloud::default();
    cloud.run(true, None);
    assert_eq!(cloud.polls, 2);
    assert_eq!(cloud.changes, 11);
    let expected = cloud.resources.clone();
    cloud.run(true, None);
    assert_eq!(cloud.changes, 11);
    for n in 1..=11 {
        let mut interrupted = Cloud::default();
        interrupted.run(false, Some(n));
        interrupted.run(true, None);
        assert_eq!(interrupted.changes, 11);
        assert_eq!(interrupted.resources, expected);
    }
    for (key, role) in expected.iter().filter(|(k, _)| k.contains("/roles/")) {
        let perms = role["includedPermissions"].as_arr().unwrap();
        if key.contains("_login_") {
            assert_eq!(perms, &[json!("iam.serviceAccounts.getAccessToken")]);
        } else if key.contains("_upload_") {
            assert_eq!(
                perms,
                &[
                    json!("storage.objects.create"),
                    json!("storage.objects.get")
                ]
            );
        } else if key.contains("_backup_") {
            assert_eq!(
                perms,
                &[
                    json!("compute.disks.addResourcePolicies"),
                    json!("compute.resourcePolicies.create"),
                    json!("compute.resourcePolicies.get"),
                    json!("compute.resourcePolicies.use"),
                    json!("compute.snapshots.list"),
                ]
            );
        } else {
            assert!(!perms.contains(&json!("compute.disks.addResourcePolicies")));
            assert!(perms.contains(&json!("compute.instances.create")));
            assert!(perms
                .iter()
                .all(|p| p.as_str().unwrap().starts_with("compute.")
                    && !p.as_str().unwrap().ends_with(".delete")));
        }
    }
}

/// A project set up before the daily backup gains its role and grant by
/// repeating bootstrap. Nothing that is already there changes.
#[test]
fn an_older_deployment_gains_only_the_backup_role() {
    let mut cloud = Cloud::default();
    cloud.run(true, None);
    let complete = cloud.resources.clone();
    let id = "td_forge_backup_forge_test";
    let role = format!("https://iam.googleapis.com/v1/projects/git-forge-1/roles/{id}");
    assert!(cloud.resources.remove(&role).is_some());
    let policy = cloud
        .resources
        .get_mut(&format!("{PROJECT}:getIamPolicy"))
        .unwrap();
    let older: Vec<_> = policy["bindings"]
        .as_arr()
        .unwrap()
        .iter()
        .filter(|b| !b["role"].as_str().unwrap().ends_with(id))
        .cloned()
        .collect();
    assert_eq!(older.len(), 1);
    policy.insert("bindings", older);
    cloud.changes = 0;
    cloud.run(true, None);
    assert_eq!(cloud.changes, 2);
    assert_eq!(cloud.resources, complete);
}

#[test]
fn refuse_drift_and_unconfirmed_grants() {
    let mut cloud = Cloud::default();
    cloud.run(true, None);
    for (url, key, val) in [
        (BUCKET, "projectNumber", json!("2346")),
        (
            BUCKET,
            "iamConfiguration",
            json!({"publicAccessPrevention":"inherited"}),
        ),
        (ACCOUNT, "disabled", json!(true)),
        (ACCOUNT, "description", json!("another context")),
        (
            "https://iam.googleapis.com/v1/projects/git-forge-1/roles/td_forge_compute_forge_test",
            "includedPermissions",
            json!(["compute.instances.delete"]),
        ),
    ] {
        let mut copy = cloud.clone();
        copy.resources.get_mut(url).unwrap().insert(key, val);
        copy.run(false, None);
        assert_eq!(copy.changes, 11);
    }
    Cloud {
        stale: true,
        ..Cloud::default()
    }
    .run(false, None);
    for user in [
        "allUsers",
        "user:ops@example.org",
        "test@example.org\n",
        "abc@project.iam.gserviceaccount.com",
        "two@x@z.org",
    ] {
        let out = Command::new(BIN)
            .args(["exchange", PROFILE, "bootstrap", user])
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
}

#[test]
fn inspect_impersonation_policy_before_any_grant() {
    for grant in [
        json!({"role":"roles/viewer","members":["allUsers"]}),
        json!({"role":"projects/git-forge-1/roles/td_forge_login_forge_test","members":["user:primary@example.org"],"condition":{"expression":"false"}}),
    ] {
        let mut cloud = Cloud::default();
        let key = format!("{ACCOUNT}:getIamPolicy?options.requestedPolicyVersion=3");
        cloud
            .resources
            .insert(key, json!({"version":3,"etag":"ACAB","bindings":[grant]}));
        cloud.run(false, None);
        assert_eq!(cloud.changes, 7);
    }
}
