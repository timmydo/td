//! Live development-profile boundary checks. TMPDIR must be outside /tmp,
//! which workspace admission reserves, for example this worktree's scratch.
#![forbid(unsafe_code)]

#[path = "support/i386.rs"]
mod i386;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn nested_probe_foreign_calls_are_fixed() {
    let source = td_source_scan::strip_comments(include_str!("support/development_probe.rs"));
    let source: String = source.split_whitespace().collect();
    assert_eq!(source.matches("#[allow(unsafe_code)]").count(), 1);
    assert!(source.contains("#![deny(unsafe_code)]"));
    assert_eq!(source.matches("unsafe{").count(), 3);
    for call in [
        "unsafe{unshare(NEWUSER_NEWNS)}",
        "unsafe{syscall(250,0usize,0usize,0usize,0usize,0usize)}",
        r#"unsafe{syscall(428,AT_FDCWD,c"../repository".as_ptr(),OPEN_TREE_CLONE)}"#,
    ] {
        assert!(source.contains(call), "{call}");
    }
    assert!(source.contains("constNEWUSER_NEWNS:c_int=0x1000_0000|0x0002_0000;"));
    assert!(source.contains("constAT_FDCWD:c_int=-100;"));
    assert!(source.contains("constOPEN_TREE_CLONE:c_int=1;"));
}

#[test]
#[ignore = "requires user namespaces and TMPDIR inside the worktree scratch"]
fn development_shares_host_network_and_hides_ungranted_files() -> Result<(), Box<dyn Error>> {
    let owned = td_fs::TempDir::new("development")?;
    let base = fs::canonicalize(owned.path())?;
    for name in ["home", "tree"] {
        fs::create_dir(base.join(name))?;
    }
    fs::set_permissions(base.join("home"), fs::Permissions::from_mode(0o700))?;
    let mut scratch = String::new();
    for name in ["tmp", "var-tmp", "shm", "run"] {
        let path = base.join(name);
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o1777))?;
        scratch.push_str(&format!("scratch={}\n", path.display()));
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/development_probe.rs");
    let compiler = Command::new("rustc")
        .args(["--edition=2021", "-Clinker-features=-lld"])
        .arg(source)
        .arg("-o")
        .arg(base.join("tree/nested-probe"))
        .output()?;
    assert!(
        compiler.status.success(),
        "{}",
        String::from_utf8_lossy(&compiler.stderr)
    );
    i386::write_probe(&base.join("tree/compat-probe"))?;
    let repository = base.join("repository");
    for name in [
        "objects/info",
        "worktrees",
        "branches",
        "hooks",
        "info",
        "remotes",
    ] {
        fs::create_dir_all(repository.join(name))?;
    }
    for name in ["commondir", "config", "config.worktree", "shallow"] {
        fs::write(repository.join(name), "protected")?;
    }
    let secret = base.join("ungranted");
    fs::write(&secret, "host-only")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    fs::write(
        base.join("tree/inputs"),
        format!(
            "{}\n{}\n{}\n",
            listener.local_addr()?,
            fs::read_link("/proc/self/ns/net")?.display(),
            secret.display()
        ),
    )?;
    let spec = base.join("spec");
    fs::write(
        &spec,
        format!(
            "format=1\nprofile=development\nentry={}\nhome={}\n{scratch}worktree={}\nrepository={}\n",
            fs::canonicalize(std::env::current_exe()?)?.display(),
            base.join("home").display(),
            base.join("tree").display(),
            repository.display()
        ),
    )?;
    fs::set_permissions(&spec, fs::Permissions::from_mode(0o600))?;
    let server = std::thread::spawn(move || -> std::io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => return stream.write_all(b"host-reached"),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    });
    let reply = run_probe(&spec, "development_probe")?;
    let served = server.join().map_err(|_| "host listener panicked")?;
    served?;
    assert!(reply.contains("development-boundary=passed"), "{reply}");
    let reply = run_probe(&spec, "persistence_probe")?;
    assert!(reply.contains("persistent-state=passed"), "{reply}");
    assert_eq!(fs::read_to_string(repository.join("config"))?, "protected");
    Ok(())
}

fn run_probe(spec: &Path, probe: &str) -> Result<String, Box<dyn Error>> {
    let (mut channel, entry) = UnixStream::pair()?;
    channel.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-jail"))
        .args(["--workspace", &std::process::id().to_string()])
        .arg(spec)
        .args(["--exact", probe, "--ignored", "--nocapture"])
        .stdin(Stdio::from(OwnedFd::from(entry.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(entry)))
        .stderr(Stdio::piped())
        .spawn()?;
    let mut reply = String::new();
    let read = channel.read_to_string(&mut reply);
    if read.is_err() {
        let _ = child.kill();
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{reply}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    read?;
    Ok(reply)
}

#[test]
#[ignore = "invoked only by the development jail fixture"]
fn development_probe() -> Result<(), Box<dyn Error>> {
    if !std::env::current_exe()?.starts_with("/opt/workspace/bin") {
        return Ok(());
    }
    let input = fs::read_to_string("inputs")?;
    let mut lines = input.lines();
    let address = lines.next().ok_or("missing host address")?;
    let network = lines.next().ok_or("missing host network")?;
    let secret = lines.next().ok_or("missing host secret path")?;

    assert_eq!(
        fs::read_link("/proc/self/ns/net")?.to_string_lossy(),
        network
    );
    assert!(!Path::new(secret).exists());
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert_eq!(response, "host-reached");
    let unix = UnixListener::bind("local.sock")?;
    let client = UnixStream::connect("local.sock")?;
    let (_accepted, _) = unix.accept()?;
    drop(client);
    let (_a, _b) = UnixDatagram::pair()?;
    assert!(fs::metadata("/etc/resolv.conf")?.is_file());
    assert!(fs::write("/etc/resolv.conf", "changed").is_err());
    for path in ["/tmp", "/var/tmp", "/dev/shm", "/run"] {
        fs::write(Path::new(path).join("retained"), "first job")?;
    }
    let home = std::env::var_os("HOME").ok_or("no home")?;
    let executable = Path::new(&home).join("probe");
    fs::copy(std::env::current_exe()?, &executable)?;
    assert!(Command::new(executable)
        .args(["--exact", "home_probe", "--ignored"])
        .status()?
        .success());
    let nested = Command::new("./nested-probe").output()?;
    if !nested.status.success() {
        println!(
            "nested probe {}: {}",
            nested.status,
            String::from_utf8_lossy(&nested.stderr)
        );
        return Err("nested probe failed".into());
    }
    assert!(Command::new("./compat-probe").status()?.success());
    println!("\ndevelopment-boundary=passed");
    Ok(())
}

#[test]
#[ignore = "invoked only by the development jail fixture"]
fn persistence_probe() -> Result<(), Box<dyn Error>> {
    if !std::env::current_exe()?.starts_with("/opt/workspace/bin") {
        return Ok(());
    }
    for path in ["/tmp", "/var/tmp", "/dev/shm", "/run"] {
        assert_eq!(
            fs::read_to_string(Path::new(path).join("retained"))?,
            "first job"
        );
    }
    println!("persistent-state=passed");
    Ok(())
}

#[test]
#[ignore = "invoked only by the executable-home probe"]
fn home_probe() {}
