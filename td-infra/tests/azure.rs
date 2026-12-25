//! A mail server's whole life against a local Azure: this program is also
//! the td-net that td-infra starts.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};

#[path = "support/fake_azure.rs"]
mod fake_azure;
use fake_azure::Azure;

const EXAMPLE: &str = include_str!("../mail.example.json");
const USER: &str = "55555555-5555-5555-5555-555555555555";
const DATA: &str = "Microsoft.Compute/disks/mail-data";
const MACHINE: &str = "Microsoft.Compute/virtualMachines/mail";
const FIREWALL: &str = "Microsoft.Network/networkSecurityGroups/mail";

struct World {
    dir: td_fs::TempDir,
    azure: Azure,
}

impl World {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_td-infra"));
        command
            .env_clear()
            .env("TD_INFRA_HOME", self.dir.join("state"))
            .env("TD_INFRA_NET", std::env::current_exe().unwrap())
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let output = self.command(args).output().unwrap();
        let (out, err) = (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        );
        assert!(!err.contains("panicked"), "{err}");
        if output.status.success() {
            Ok(out)
        } else {
            Err(err)
        }
    }

    fn mx(&self, args: &[&str]) -> Result<String, String> {
        self.run(&[&["--context", "mx"], args].concat())
    }

    fn refused(&self, args: &[&str], why: &str) {
        let error = self.mx(args).unwrap_err();
        assert!(error.contains(why), "{args:?} {error}");
    }

    /// Runs a command that signs in, answering as `account` would.
    fn sign_in(&self, args: &[&str], signer: &str, account: &str) -> Result<String, String> {
        let words = [&["--context", "mx", "--browser", "print"], args].concat();
        let mut child = self
            .command(&words)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = BufReader::new(child.stderr.take().unwrap());
        let mut lines = [const { String::new() }; 3];
        for line in &mut lines {
            errors.read_line(line).unwrap();
        }
        assert!(lines[0].starts_with(signer), "{lines:?}");
        let link = lines[2].trim_end();
        assert!(link.starts_with("https://login.microsoftonline.com/33333333-3333-3333-3333-333333333333/oauth2/v2.0/authorize?client_id=44444444-4444-4444-4444-444444444444&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A"), "{link}");
        assert!(link.contains("&scope=https%3A%2F%2Fmanagement.azure.com%2F%2F.default&"));
        assert!(link.contains("&code_challenge_method=S256&"));
        let part = |key: &str| {
            let (_, rest) = link.split_once(key).unwrap();
            rest.split('&').next().unwrap().to_string()
        };
        let port: u16 = part("localhost%3A").parse().unwrap();
        let token = format!("{}/{account}", self.azure.0.display());
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            socket,
            "GET /?code={}&state={}&session_state=6 HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n",
            token.replace('/', "%2F"),
            part("&state=")
        )
        .unwrap();
        assert!(std::io::read_to_string(socket)
            .unwrap()
            .starts_with("HTTP/1.1 200"));
        let (mut out, mut err) = (String::new(), String::new());
        errors.read_to_string(&mut err).unwrap();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert!(!err.contains("panicked"), "{err}");
        assert!(!out.contains(&token) && !err.contains(&token));
        if child.wait().unwrap().success() {
            Ok(out)
        } else {
            Err(err)
        }
    }

    fn login(&self, account: &str) -> Result<String, String> {
        self.sign_in(
            &["login"],
            "Choose the daily account of td-infra-mail,",
            account,
        )
    }

    fn bootstrap(&self) -> Result<String, String> {
        self.sign_in(
            &["apply", "bootstrap", USER],
            "Choose the owner of subscription 11111111-1111-1111-1111-111111111111.",
            "owner",
        )
    }

    fn token(&self) -> PathBuf {
        self.dir.join("state/mx/azure.token")
    }

    /// Makes the stored login `minutes` old.
    fn age(&self, minutes: u64) {
        let then = SystemTime::now() - Duration::from_secs(minutes * 60);
        let file = File::options().write(true).open(self.token()).unwrap();
        file.set_modified(then).unwrap();
    }

    fn vhd(&self, image: &str) -> String {
        const DISK: u64 = 24 << 20;
        let mut footer = [0; 512];
        footer[..8].copy_from_slice(b"conectix");
        footer[48..56].copy_from_slice(&DISK.to_be_bytes());
        footer[63] = 2;
        let sum = footer.iter().map(|&b| u32::from(b)).sum::<u32>();
        footer[64..68].copy_from_slice(&(!sum).to_be_bytes());
        let path = self.dir.join(format!("{image}.vhd"));
        let file = File::create(&path).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        file.write_all_at(&footer, DISK).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// The requests that changed something since the last look.
    fn writes(&self) -> Vec<String> {
        let mut log = self.azure.log();
        log.retain(|line| !line.starts_with("GET "));
        for line in &mut log {
            for prefix in [
                "/resourceGroups/td-infra-mail/providers/",
                "/resourcegroups/",
            ] {
                *line = line.replace(prefix, "");
            }
        }
        log
    }
}

fn placeholders(world: &World) {
    let path = world.dir.join("example.json");
    fs::write(&path, EXAMPLE).unwrap();
    world
        .run(&["context", "create", "mx", path.to_str().unwrap()])
        .unwrap();
    for words in [
        &["login"][..],
        &["apply", "bootstrap", USER],
        &["apply", "mail"],
        &["status", "mail"],
    ] {
        world.refused(words, "placeholder");
    }
    fs::remove_dir_all(world.dir.join("state")).unwrap();
}

fn prepare(world: &World) {
    let ids = ["subscription", "tenant", "client"];
    let mut profile = EXAMPLE.to_string();
    for (key, digit) in ids.iter().zip(["1", "3", "4"]) {
        let zero = "00000000-0000-0000-0000-000000000000";
        profile = profile.replace(
            &format!(r#""{key}": "{zero}""#),
            &format!(r#""{key}": "{}""#, zero.replace('0', digit)),
        );
    }
    let path = world.dir.join("mail.json");
    fs::write(&path, profile).unwrap();
    world
        .run(&["context", "create", "mx", path.to_str().unwrap()])
        .unwrap();
    world.run(&["context", "use", "mx"]).unwrap();
    for words in [
        &["apply", "mail"][..],
        &["login"],
        &["apply", "bootstrap", USER],
    ] {
        world.run(words).unwrap_err();
    }
    world.refused(&["status", "mail"], "missing credential");
    world.refused(
        &["--browser", "print", "status", "mail"],
        "applies only to a command that signs in",
    );
    world.refused(
        &["apply", "bootstrap", "me@example.org"],
        "object identifier",
    );
    assert!(world.azure.log().is_empty());
}

fn bootstrap(world: &World) {
    world.azure.set("unregistered", "");
    assert!(world.bootstrap().unwrap_err().contains("register "));
    fs::remove_file(world.azure.0.join("unregistered")).unwrap();
    assert!(world.writes().is_empty());
    // Interrupted after the disk, then repeated.
    world.azure.set("lose", &format!("PUT {DATA}"));
    world.bootstrap().unwrap_err();
    assert_eq!(
        world.writes(),
        ["PUT td-infra-mail", &format!("PUT {DATA}")]
    );
    let done = world.bootstrap().unwrap();
    assert!(done.contains(r#""group":"td-infra-mail""#), "{done}");
    let writes = world.writes();
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(
        writes[0],
        format!("PUT {DATA}/providers/Microsoft.Authorization/locks/keep")
    );
    assert!(writes[1].starts_with("PUT Microsoft.Authorization/roleAssignments/"));
    world.bootstrap().unwrap();
    assert!(world.writes().is_empty());
    assert!(!world.token().exists(), "the owner's token is not kept");
}

fn login(world: &World) {
    for (account, why) in [
        ("owner", "reaches beyond"),
        ("paged", "reaches beyond"),
        ("other", "reaches beyond"),
        ("none", "sees no resource group"),
        ("brief", "shorter than 55 minutes"),
    ] {
        let error = world.login(account).unwrap_err();
        assert!(error.contains(why), "{account} {error}");
        assert!(!world.token().exists());
    }
    let done = world.login("daily").unwrap();
    assert!(done.contains(r#""login":true"#), "{done}");
    assert_eq!(world.token().metadata().unwrap().mode() & 0o777, 0o600);
    assert!(world.writes().is_empty());
}

fn upload(world: &World) {
    let disk = "Microsoft.Compute/disks/mail-001-upload";
    let image = "Microsoft.Compute/images/mail-001";
    let vhd = world.vhd("mail-001");
    world.refused(&["apply", "mail"], "the image is missing");
    let run = |path: &str| world.mx(&["apply", "mail", "upload", path]);
    assert!(run(&world.vhd("mail-002"))
        .unwrap_err()
        .contains("IMAGE.vhd"));
    assert!(run("mail-001.vhd").unwrap_err().contains("IMAGE.vhd"));
    File::options()
        .write(true)
        .open(&vhd)
        .unwrap()
        .set_len(24 << 20)
        .unwrap();
    assert!(run(&vhd).unwrap_err().contains("fixed VHD"));
    world.vhd("mail-001");
    world.age(16);
    assert!(run(&vhd).unwrap_err().contains("under 15 minutes"));
    world.age(56);
    world.refused(&["status", "mail"], "stale credential");
    world.age(0);
    assert!(world.writes().is_empty());

    // The transfer breaks and leaves its grant behind.
    world.azure.set("lose", &format!("UPLOAD {disk}"));
    assert!(run(&vhd).unwrap_err().contains("upload failed"));
    assert_eq!(
        world.writes(),
        [format!("PUT {disk}"), format!("UPLOAD {disk}")]
    );
    // The next one starts over, and its image request is answered too late.
    world.azure.set("lose", &format!("PUT {image}"));
    run(&vhd).unwrap_err();
    assert_eq!(
        world.writes(),
        [
            format!("POST {disk}/endGetAccess"),
            format!("DELETE {disk}"),
            format!("PUT {disk}"),
            format!("UPLOAD {disk}"),
            format!("PUT {image}"),
        ]
    );
    // The image exists, so only the temporary disk is left to remove.
    let done = run(&vhd).unwrap();
    assert!(done.contains(r#""created":false"#), "{done}");
    assert_eq!(world.writes(), [format!("DELETE {disk}")]);
    assert!(!world.azure.has(disk) && world.azure.has(image));
}

fn provision(world: &World) {
    let status = world.mx(&["status", "mail"]).unwrap();
    assert!(status.contains(r#""kind":"machine","state":"absent""#));
    assert!(status.contains(r#""type":"status","ready":false,"address":null"#));
    world.refused(
        &["status", "mail", "records", "example.org"],
        "no public address",
    );
    world.azure.set("lose", &format!("PUT {MACHINE}"));
    world.mx(&["apply", "mail"]).unwrap_err();
    assert_eq!(
        world.writes(),
        [
            &format!("PUT {FIREWALL}"),
            "PUT Microsoft.Network/virtualNetworks/mail",
            "PUT Microsoft.Network/publicIPAddresses/mail",
            "PUT Microsoft.Network/networkInterfaces/mail",
            &format!("PUT {MACHINE}"),
        ]
    );
    let done = world.mx(&["apply", "mail"]).unwrap();
    assert!(world.writes().is_empty());
    assert_eq!(world.run(&["status", "mail"]).unwrap(), done);
    let last = done.lines().last().unwrap();
    assert_eq!(
        last,
        format!(
            r#"{{"type":"status","ready":true,"machine_id":"{}","image":"mail-001","power":"running","address":"203.0.113.9","host":"mx.example.org"}}"#,
            world.azure.machine_id()
        )
    );
    assert_eq!(
        world
            .mx(&["status", "mail", "records", "example.org"])
            .unwrap(),
        concat!(
            r#"{"type":"record","name":"mx.example.org","kind":"A","value":"203.0.113.9","ttl":300}"#,
            "\n",
            r#"{"type":"record","name":"example.org","kind":"MX","value":"10 mx.example.org","ttl":300}"#,
            "\n"
        )
    );
    world.refused(
        &["status", "mail", "records", "Example"],
        "lowercase domain",
    );
}

/// A resource someone changed is reported and never overwritten.
fn drift(world: &World) {
    let file = world.azure.file(FIREWALL);
    let good = fs::read_to_string(&file).unwrap();
    fs::write(&file, good.replace("192.0.2.42/32", "0.0.0.0/0")).unwrap();
    world.refused(&["apply", "mail"], "differs from the profile");
    let status = world.mx(&["status", "mail"]).unwrap();
    assert!(status.contains(r#""kind":"security-group","state":"different""#));
    assert!(status.contains(r#""ready":false"#));
    assert!(world.writes().is_empty());
    fs::write(&file, good).unwrap();
}

fn replace(world: &World) {
    let old = world.azure.machine_id();
    let run = |id: &str| world.mx(&["apply", "mail", "replace", id]);
    assert!(run(&old).unwrap_err().contains("already runs"));
    world
        .run(&["context", "set-image", "mx", "mail-002"])
        .unwrap();
    assert!(run(&old).unwrap_err().contains("the image is missing"));
    let vhd = world.vhd("mail-002");
    let done = world.mx(&["apply", "mail", "upload", &vhd]).unwrap();
    assert!(done.contains(r#""created":true"#));
    world.refused(&["apply", "mail"], "use apply mail replace");
    assert!(run(USER).unwrap_err().contains("not the current machine"));

    let file = world.azure.file(MACHINE);
    let good = fs::read_to_string(&file).unwrap();
    // The last of the three is the interface's.
    for (old, new) in [
        (
            r#""caching":"None","deleteOption":"Detach""#,
            r#""deleteOption":"Delete""#,
        ),
        (
            r#""primary":true,"deleteOption":"Detach""#,
            r#""deleteOption":"Delete""#,
        ),
        ("mail-data", "other-data"),
    ] {
        assert!(good.contains(old));
        fs::write(&file, good.replace(old, new)).unwrap();
        let error = run(&world.azure.machine_id()).unwrap_err();
        assert!(error.contains("leave its disks"), "{error}");
    }
    fs::write(&file, good).unwrap();
    world.writes();

    // Interrupted while Azure still deletes the machine, and later while
    // the disk is still held: `apply mail` waits for both.
    world.azure.set("lose", &format!("DELETE {MACHINE}"));
    run(&old).unwrap_err();
    assert_eq!(world.writes(), [format!("DELETE {MACHINE}")]);
    world.azure.set("refuse", &format!("PUT {MACHINE}"));
    world.mx(&["apply", "mail"]).unwrap_err();
    assert_eq!(world.writes(), [format!("PUT {MACHINE}")]);
    world.azure.set("detaching", "xx");
    let done = world.mx(&["apply", "mail"]).unwrap();
    assert_eq!(world.writes(), [format!("PUT {MACHINE}")]);
    let new = world.azure.machine_id();
    assert_ne!(old, new);
    assert!(done.contains(&format!(
        r#""ready":true,"machine_id":"{new}","image":"mail-002""#
    )));
    for kept in [
        DATA,
        "Microsoft.Compute/disks/mail-001-os",
        "Microsoft.Compute/images/mail-001",
    ] {
        assert!(world.azure.has(kept), "{kept}");
    }

    // The first image's system disk still has its name.
    world
        .run(&["context", "set-image", "mx", "mail-001"])
        .unwrap();
    assert!(run(&new).unwrap_err().contains("already served a machine"));
    assert!(world.writes().is_empty());
    world
        .run(&["context", "set-image", "mx", "mail-003"])
        .unwrap();
    let vhd = world.vhd("mail-003");
    world.mx(&["apply", "mail", "upload", &vhd]).unwrap();
    let done = run(&new).unwrap();
    assert!(done.contains(r#""image":"mail-003""#), "{done}");
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [infra, azure, rest @ ..] = args.as_slice() {
        if infra == "infra" && azure == "azure" {
            return fake_azure::helper(rest);
        }
    }
    let dir = td_fs::TempDir::new("infra-azure").unwrap();
    let azure = fake_azure::new(&dir);
    let world = World { dir, azure };
    for step in [
        placeholders,
        prepare,
        bootstrap,
        login,
        upload,
        provision,
        drift,
        replace,
    ] {
        step(&world);
    }
    world.mx(&["logout"]).unwrap();
    assert!(!world.token().exists());
    world.refused(&["status", "mail"], "missing credential");
    ExitCode::SUCCESS
}
