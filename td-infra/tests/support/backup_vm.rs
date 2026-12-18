//! Boot a clean td guest containing only the remote copy and public test tools.
use super::{fs, recover, Command, Instant, Path, Server};
use std::io::Write;
use std::process::Stdio;

const MARK: &[u8] = b"td-forge restore ok\n";

pub(super) fn boot(kit: &Path, db: &str, forge: &str, copy: &str, expected: &str, config: &Path) {
    assert!(kit.is_absolute());
    let scratch = td_fs::TempDir::new("replacement").unwrap();
    let root = scratch.join("root");
    fs::create_dir(&root).unwrap();
    for name in [
        "td", "dev", "proc", "sys", "tmp", "work", "vault", "work/run",
    ] {
        td_fs::private_dir(&root.join(name)).unwrap();
    }
    for (src, dest) in [
        (kit.join("bin"), root.join("bin")),
        (kit.join("lib"), root.join("lib")),
        (kit.join("td/store"), root.join("td/store")),
        (
            Path::new(copy).to_path_buf(),
            root.join("vault")
                .join(Path::new(copy).file_name().unwrap()),
        ),
    ] {
        assert!(Command::new("/bin/cp")
            .args(["-R", "-P", "--reflink=auto", "--"])
            .arg(src)
            .arg(dest)
            .status()
            .unwrap()
            .success());
    }
    std::os::unix::fs::symlink("/lib", root.join("lib64")).unwrap();
    for (program, name) in [
        (db, "db"),
        (forge, "forge"),
        (env!("CARGO_BIN_EXE_td-infra"), "infra"),
    ] {
        fs::copy(program, root.join(name)).unwrap();
    }
    fs::copy(std::env::current_exe().unwrap(), root.join("probe")).unwrap();
    fs::copy(config, root.join("work/db.conf")).unwrap();
    fs::write(root.join("expected"), expected).unwrap();
    for (file, size) in [
        ("system.raw", 4u64 << 30),
        ("result.raw", 1 << 20),
        ("empty.cpio", 512),
    ] {
        fs::File::create_new(scratch.join(file))
            .unwrap()
            .set_len(size)
            .unwrap();
    }
    assert!(Command::new("/bin/mkfs.btrfs")
        .current_dir(&scratch)
        .args(["-q", "-r", "root", "system.raw"])
        .status()
        .unwrap()
        .success());
    let log = scratch.join("log");
    let start = Instant::now();
    let mut vm=Server(Command::new(kit.join("td-vmm"))
        .current_dir(&scratch).env_clear().arg(kit.join("bzImage"))
        .args(["empty.cpio","console=ttyS0 panic=-1 root=/dev/vda rootfstype=btrfs rw rootwait init=/probe -- --ignored --exact vm::guest --nocapture",
        "--acpi","--cpus","2","--memory-mib","1536","--disk-rw","system.raw","--install-target","result.raw"])
        .stdin(Stdio::null()).stdout(fs::File::create(&log).unwrap()).spawn().unwrap());
    loop {
        if let Some(status) = vm.0.try_wait().unwrap() {
            let result = fs::read(scratch.join("result.raw")).unwrap();
            assert!(
                status.success() && result.starts_with(MARK),
                "{}",
                String::from_utf8_lossy(&fs::read(log).unwrap())
            );
            break;
        }
        assert!(start.elapsed().as_secs() < 180);
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    eprintln!(
        "replacement boot, restore, barrier check, fsck and shutdown took {:?}",
        start.elapsed()
    );
}

#[test]
#[ignore = "PID 1 of the replacement guest only"]
fn guest() {
    if std::process::id() != 1
        || Path::new("/proc/self").exists()
        || !Path::new("/expected").is_file()
    {
        return;
    }
    for (kind, path) in [("devtmpfs", "/dev"), ("proc", "/proc"), ("sysfs", "/sys")] {
        assert!(Command::new("/bin/mount")
            .args(["-t", kind, kind, path])
            .status()
            .unwrap()
            .success());
    }
    let copy = fs::read_dir("/vault")
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let expected = fs::read_to_string("/expected").unwrap();
    recover(
        Path::new("/work"),
        "/db",
        "/forge",
        "/infra",
        "/work/run",
        copy.to_str().unwrap(),
        &expected,
    );
    let mut result = fs::File::options().write(true).open("/dev/vdb").unwrap();
    result.write_all(MARK).unwrap();
    result.sync_all().unwrap();
    Command::new("/bin/poweroff").status().unwrap();
}
