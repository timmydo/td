//! A resource group on disk, behind td-net's `infra azure` forms. A token
//! is the state directory followed by the account: `DIR/owner`.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const SUBSCRIPTION: &str =
    "https://management.azure.com/subscriptions/11111111-1111-1111-1111-111111111111";
const GROUP: &str = "/resourceGroups/td-infra-mail/providers/";

pub struct Azure(pub PathBuf);

impl Azure {
    /// Where a resource's body is kept, by its identifier in the group.
    pub fn file(&self, id: &str) -> PathBuf {
        self.0.join(id.replace('/', "+"))
    }
    pub fn has(&self, id: &str) -> bool {
        self.file(id).exists()
    }
    /// A flag that is spent when seen.
    fn spend(&self, flag: &str) -> bool {
        fs::remove_file(self.0.join(flag)).is_ok()
    }
    pub fn set(&self, flag: &str, text: &str) {
        fs::write(self.0.join(flag), text).unwrap();
    }
    /// The requests since the last call.
    pub fn log(&self) -> Vec<String> {
        let log = fs::read_to_string(self.0.join("log")).unwrap_or_default();
        self.set("log", "");
        log.lines().map(String::from).collect()
    }
    fn count(&self) -> usize {
        fs::read_to_string(self.0.join("machines")).map_or(0, |s| s.len())
    }
    /// Whether a condition that passes after some reads still holds. A
    /// deleted machine reads as such twice more, and can free the data disk
    /// before it is gone or hold it for a while longer.
    fn still(&self, what: &str) -> bool {
        let left = fs::read_to_string(self.0.join(what)).unwrap_or_default();
        self.set(what, left.get(1..).unwrap_or_default());
        !left.is_empty()
    }
    fn deleting(&self) -> bool {
        fs::metadata(self.0.join("deleting")).is_ok_and(|m| m.len() != 0)
    }
    pub fn machine_id(&self) -> String {
        format!("22222222-2222-2222-2222-{:012}", self.count())
    }

    /// What Azure adds to a resource while reading it back.
    fn extra(&self, id: &str) -> String {
        let state = if self.spend(&format!("{}.new", id.replace('/', "+"))) {
            "Creating"
        } else {
            "Succeeded"
        };
        let mut more = format!(r#""provisioningState":"{state}","resourceGuid":"x","#);
        if id.ends_with("-data") {
            let machine = self.has("Microsoft.Compute/virtualMachines/mail");
            let used = self.still("detaching") || (machine && !self.deleting());
            let word = if used { "Attached" } else { "Unattached" };
            more += &format!(r#""diskState":"{word}","#);
        } else if id.ends_with("-upload") {
            let word = fs::read_to_string(self.0.join("transfer")).unwrap();
            more += &format!(r#""diskState":"{word}","#);
        } else if id.contains("publicIPAddresses") {
            more += r#""ipAddress":"203.0.113.9","#;
        } else if id.contains("virtualMachines") {
            more += &format!(
                r#""vmId":"{}","instanceView":{{"statuses":[{{"code":"ProvisioningState/succeeded"}},{{"code":"PowerState/running"}}]}},"#,
                self.machine_id()
            );
        }
        more
    }
}

fn answer(status: u16, body: &str) -> ExitCode {
    println!(r#"{{"status":{status},"body":{body}}}"#);
    ExitCode::SUCCESS
}

pub fn helper(args: &[String]) -> ExitCode {
    assert_eq!(std::env::vars_os().count(), 0);
    let input = || std::io::read_to_string(std::io::stdin()).unwrap();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words == ["exchange"] {
        let request = td_json::parse(&input()).unwrap();
        let field = |name: &str| request.get(name).unwrap().as_str().unwrap();
        assert_eq!(field("tenant"), "33333333-3333-3333-3333-333333333333");
        assert_eq!(field("client_id"), "44444444-4444-4444-4444-444444444444");
        assert_eq!(field("code_verifier").len(), 43);
        assert!(request.get("port").unwrap().as_u64().unwrap() >= 1024);
        let code = field("code");
        let seconds = if code.ends_with("/brief") { 3299 } else { 3600 };
        println!(r#"{{"access_token":"{code}","expires_in":{seconds}}}"#);
        return ExitCode::SUCCESS;
    }
    let (token, body, call) = match words.as_slice() {
        ["operator", call @ ..] => {
            let input = input();
            let (token, body) = input.split_once('\n').unwrap();
            (token.to_string(), body.to_string(), call)
        }
        [file, call @ ..] => (fs::read_to_string(file).unwrap(), input(), call),
        [] => panic!(),
    };
    let (dir, account) = token.rsplit_once('/').unwrap();
    let azure = Azure(dir.into());
    let (method, url) = (call[0], call[1]);
    let path = url.strip_prefix(SUBSCRIPTION).unwrap();
    let (path, query) = path.split_once('?').unwrap();
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(azure.0.join("log"))
        .unwrap();
    writeln!(log, "{method} {path}").unwrap();
    assert!(query.starts_with("api-version=20"));

    if path == "/resourcegroups" {
        assert_eq!((method, words[0]), ("GET", "operator"));
        let own = r#"{"name":"TD-infra-mail"}"#;
        return answer(
            200,
            &match account {
                "none" => r#"{"value":[]}"#.to_string(),
                "daily" | "brief" => format!(r#"{{"value":[{own}]}}"#),
                "other" => r#"{"value":[{"name":"td-infra-mail2"}]}"#.to_string(),
                "paged" => format!(r#"{{"value":[{own}],"nextLink":"https://x"}}"#),
                _ => format!(r#"{{"value":[{own},{{"name":"another"}}]}}"#),
            },
        );
    }
    if path.starts_with("/providers/") {
        let word = if azure.0.join("unregistered").exists() {
            "NotRegistered"
        } else {
            "Registered"
        };
        return answer(200, &format!(r#"{{"registrationState":"{word}"}}"#));
    }
    let id = if path == "/resourcegroups/td-infra-mail" {
        "group"
    } else {
        path.strip_prefix(GROUP).unwrap()
    };
    let bootstrap = id == "group" || id.contains("Authorization");
    let owner = words[0] == "operator";
    assert_eq!(account, if owner { "owner" } else { "daily" });
    // A failure on demand, before or after the request took effect.
    let fails = |flag: &str| {
        fs::read_to_string(azure.0.join(flag)).is_ok_and(|text| text == format!("{method} {id}"))
            && azure.spend(flag)
    };
    if fails("refuse") {
        return ExitCode::FAILURE;
    }
    let file = azure.file(id);
    let code = match method {
        "GET" => {
            let Ok(body) = fs::read_to_string(&file) else {
                return answer(404, "{}");
            };
            if id.contains("virtualMachines") && azure.still("deleting") {
                if !azure.deleting() {
                    azure.set("detaching", "xx");
                    fs::remove_file(&file).unwrap();
                }
                let body = body.replacen(
                    r#""properties":{"#,
                    r#""properties":{"provisioningState":"Deleting","#,
                    1,
                );
                return answer(200, &body);
            }
            let body = body
                .replace("/resourceGroups/", "/resourcegroups/")
                .replacen(
                    r#""properties":{"#,
                    &format!(r#""properties":{{{}"#, azure.extra(id)),
                    1,
                );
            return answer(200, &body);
        }
        "PUT" => {
            assert!(!file.exists(), "overwrites {id}");
            assert_eq!(owner, bootstrap || id.ends_with("-data"), "{id}");
            assert!(id == "group" || azure.has("group"));
            td_json::parse(&body).unwrap();
            fs::write(&file, &body).unwrap();
            fs::write(file.with_extension("new"), "").unwrap();
            if id.ends_with("-upload") {
                azure.set("transfer", "ReadyToUpload");
            } else if id.contains("/images/") {
                assert_eq!(
                    fs::read_to_string(azure.0.join("transfer")).unwrap(),
                    "Unattached"
                );
            } else if id.contains("virtualMachines") {
                let body = td_json::parse(&body).unwrap();
                let disk = body
                    .get("properties")
                    .and_then(|p| {
                        p.get("storageProfile")?
                            .get("osDisk")?
                            .get("name")?
                            .as_str()
                    })
                    .unwrap()
                    .to_string();
                let disk = azure.file(&format!("Microsoft.Compute/disks/{disk}"));
                assert!(!disk.exists(), "the system disk's name is taken");
                assert!(!azure.still("detaching"), "the data disk is still held");
                fs::write(disk, "{}").unwrap();
                azure.set("machines", &"x".repeat(azure.count() + 1));
            }
            201
        }
        "POST" => {
            let disk = id.strip_suffix("/endGetAccess").unwrap();
            assert!(disk.ends_with("-upload") && azure.has(disk));
            azure.set("transfer", "ReadyToUpload");
            202
        }
        "UPLOAD" => {
            assert_eq!(call[2], "eastus2");
            let bytes = fs::metadata(call[3]).unwrap().len();
            assert_eq!(
                fs::read_to_string(azure.0.join("transfer")).unwrap(),
                "ReadyToUpload"
            );
            azure.set("transfer", "ActiveUpload");
            if fails("lose") {
                return ExitCode::FAILURE;
            }
            azure.set("transfer", "Unattached");
            return answer(200, &format!(r#"{{"bytes":{bytes},"written":512}}"#));
        }
        "DELETE" => {
            if id.contains("virtualMachines") {
                azure.set("deleting", "xx");
            } else {
                assert!(id.ends_with("-upload"), "deletes {id}");
                assert_ne!(
                    fs::read_to_string(azure.0.join("transfer")).unwrap(),
                    "ActiveUpload"
                );
                fs::remove_file(&file).unwrap();
            }
            202
        }
        _ => panic!("{method}"),
    };
    if fails("lose") {
        return ExitCode::FAILURE;
    }
    answer(code, "{}")
}

/// A state directory of its own for one run.
pub fn new(dir: &Path) -> Azure {
    let state = dir.join("azure");
    fs::create_dir(&state).unwrap();
    Azure(state)
}
