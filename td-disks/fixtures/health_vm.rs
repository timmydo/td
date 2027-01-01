//! Disposable disk health oracle (DESIGN.md, "Testing disk health"). The
//! driver is also the guest's `/init`; only the guest runs the service.
#![forbid(unsafe_code)]
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

// What raid1.rs takes from td-engine.
extern crate self as td_engine;
pub use td_alloc as allocation;
#[path = "../../engine/src/cpio.rs"]
#[allow(dead_code, reason = "the oracle uses only the archive writer")]
mod cpio;
#[path = "../../engine/src/crc32.rs"]
pub mod crc32;
#[path = "../../engine/src/gpt.rs"]
#[allow(dead_code, reason = "the oracle's disks have no partitions")]
pub mod gpt;
#[path = "raid1.rs"]
#[allow(
    dead_code,
    clippy::borrow_interior_mutable_const,
    reason = "the oracle uses one layout of the recipes' module"
)]
mod raid1;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const RAID: &str = "6b1f0c52-83de-4c0a-9d5e-2f7a1c94e0b7";
const PASS: &str = "TD-DISKS-HEALTH-PASS";
const PHOTO: usize = 1 << 20;
/// Tells the second member from the first: its disk is this much longer.
const LONGER: u64 = 1 << 20;
/// The service looks at the kernel's counts once a minute.
const LOOK: Duration = Duration::from_secs(90);

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    // Before /dev is there, no /dev/null is either.
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{program} {args:?}: {} {why}", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The health part of `td-disks status`, which fails here for want of a
/// volumes service.
fn status() -> Result<String> {
    let output = Command::new("/bin/td-disks").arg("status").output()?;
    Ok(String::from_utf8(output.stdout)?)
}

fn until(within: Duration, words: &[&str]) -> Result<String> {
    let end = Instant::now() + within;
    loop {
        let text = status()?;
        if words.iter().all(|word| text.contains(word)) {
            println!("{text}");
            return Ok(text);
        }
        if Instant::now() >= end {
            return Err(format!("no {words:?} in {text}").into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The SATA disks' names, the second member's last.
fn members() -> Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/sys/class/block")? {
        let name = entry?.file_name().into_string().map_err(|_| "a name")?;
        if name.starts_with("sd") {
            let size = fs::read_to_string(format!("/sys/class/block/{name}/size"))?;
            found.push((size.trim().parse::<u64>()?, name));
        }
    }
    found.sort();
    Ok(found.into_iter().map(|(_, name)| name).collect())
}

fn guest() -> Result<()> {
    for (kind, path) in [("devtmpfs", "/dev"), ("proc", "/proc"), ("sysfs", "/sys")] {
        run("/td-init", &["mount", "-t", kind, kind, path])?;
    }
    fs::create_dir_all("/mnt/raid")?;
    let line = fs::read_to_string("/proc/cmdline")?;
    let case = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("td.health="))
        .ok_or("no case")?;
    // The kernel looks for disks beside the start of init.
    let wanted = if case == "sound" { 2 } else { 1 };
    let end = Instant::now() + Duration::from_secs(30);
    let disks = loop {
        let disks = members()?;
        if disks.len() == wanted && Path::new("/dev/nvme0n1").exists() {
            break disks;
        }
        if Instant::now() >= end {
            return Err(format!("only {disks:?} came").into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut options = String::from("nodev,nosuid");
    for disk in &disks {
        options += &format!(",device=/dev/{disk}");
    }
    if disks.len() == 1 {
        options += ",degraded";
    }
    let first = format!("/dev/{}", disks.first().ok_or("no disk")?);
    run(
        "/td-init",
        &["mount", "-t", "btrfs", "-o", &options, &first, "/mnt/raid"],
    )?;
    let started = Instant::now();
    let _service = Process(
        Command::new("/bin/td-disks")
            .arg("health-serve")
            .stdin(Stdio::null())
            .spawn()?,
    );
    let missing = format!("  {RAID} at /mnt/raid: incomplete: device 2 is missing\n");
    match case {
        "sound" => sound(&disks),
        "failing" => until(
            LOOK,
            &[
                "  nvme0n1 ",
                ": failing: it could not give back what was stored, 12 times; 3% of its",
                ": failing: it says itself that it is about to fail; 8 places that it cannot",
                &missing,
            ],
        )
        .map(drop),
        "silent" => {
            // The other disk is told before the silent one's time is over.
            until(
                Duration::from_secs(8),
                &[": healthy\n", ": not known yet: it is being asked\n"],
            )?;
            until(
                Duration::from_secs(20),
                &[": not known: it does not answer\n"],
            )?;
            println!("told after {:?}", started.elapsed());
            // The kernel gives the disk up after a minute, and the service
            // lives on to say so.
            until(
                Duration::from_secs(150),
                &[": not known: it did not answer within a minute, "],
            )
            .map(drop)
        }
        "stuck" => {
            // The other disk is told while this one hangs.
            until(
                Duration::from_secs(8),
                &[
                    ": healthy: 3% of its rated life used\n",
                    ": not known yet: it is being asked\n",
                ],
            )?;
            // It gave its verdict before it fell silent, and the filesystem
            // on it lives on after the kernel reset its link.
            until(
                Duration::from_secs(150),
                &[
                    ": failing: it says itself that it is about to fail; it did not answer \
                     within a minute, ",
                    &missing,
                ],
            )?;
            println!("told after {:?}", started.elapsed());
            fs::write("/mnt/raid/after", "x")?;
            File::open("/mnt/raid")?.sync_all()?;
            Ok(())
        }
        _ => Err("no such case".into()),
    }
}

fn sound(disks: &[String]) -> Result<()> {
    until(
        LOOK,
        &[
            ": healthy: 3% of its rated life used\n",
            ": healthy\n",
            &format!("  {RAID} at /mnt/raid: healthy: no errors on its 2 devices\n"),
        ],
    )?;
    let damaged = disks.last().ok_or("no second member")?;
    // Which copy a read takes depends on its process.
    for _ in 0..16 {
        fs::write("/proc/sys/vm/drop_caches", "3")?;
        run("/init", &["read-photo"])?;
    }
    until(
        LOOK,
        &[&format!(
            "  {RAID} at /mnt/raid: failing: {damaged} has damaged blocks: "
        )],
    )?;
    // The disk is pulled out under the mounted filesystem.
    fs::write(format!("/sys/class/block/{damaged}/device/delete"), "1")?;
    until(
        LOOK,
        &[&format!(
            "  {RAID} at /mnt/raid: incomplete: device 2 is missing; "
        )],
    )
    .map(drop)
}

/// Bytes that no other block of the disk has.
fn photo() -> Vec<u8> {
    (0..PHOTO as u32 / 4).flat_map(u32::to_le_bytes).collect()
}

fn read_photo() -> Result<()> {
    if fs::read("/mnt/raid/photo")? != photo() {
        return Err("the RAID gave back other bytes".into());
    }
    Ok(())
}

/// Change one byte of the photo on this member, where its checksum is not.
fn damage(member: &Path) -> Result<()> {
    let disk = OpenOptions::new().read(true).write(true).open(member)?;
    let photo = photo();
    let wanted = photo.get(8192..12288).ok_or("a short photo")?;
    let mut part = vec![0; 1 << 20];
    for at in (0..raid1::BYTES).step_by(part.len()) {
        disk.read_exact_at(&mut part, at)?;
        let found = part.chunks(4096).position(|block| block == wanted);
        if let Some(block) = found {
            disk.write_all_at(&[0xff], at + block as u64 * 4096 + 7)?;
            return Ok(());
        }
    }
    Err("the photo is not on the second member".into())
}

fn host(args: &[String]) -> Result<()> {
    let [vmm, kernel, init, disks, mkfs, dir] = args else {
        return Err("usage: health-vm TD-VMM KERNEL TD-INIT TD-DISKS MKFS.BTRFS NEW-DIR".into());
    };
    let dir = PathBuf::from(dir);
    fs::create_dir(&dir)?;
    let helper = fs::read(std::env::current_exe()?)?;
    let (init, disks) = (fs::read(init)?, fs::read(disks)?);
    let mut entries = Vec::new();
    for name in ["dev", "proc", "sys", "run", "bin", "mnt"] {
        entries.push(cpio::Entry {
            name,
            mode: 0o755,
            kind: cpio::Kind::Directory,
        });
    }
    for (name, bytes) in [
        ("init", &helper),
        ("td-init", &init),
        ("bin/td-disks", &disks),
    ] {
        entries.push(cpio::Entry {
            name,
            mode: 0o755,
            kind: cpio::Kind::File(bytes),
        });
    }
    let archive = dir.join("initramfs");
    fs::write(&archive, cpio::build(&entries)?)?;
    let files = dir.join("files");
    fs::create_dir(&files)?;
    fs::write(files.join("photo"), photo())?;
    let raid = raid1::make(
        Path::new(mkfs),
        RAID,
        &files,
        &dir,
        raid1::Layout::Whole,
        (raid1::Sums::Crc32c, raid1::Space::Tree),
    )?;
    let [first, second] = raid.as_slice() else {
        return Err("no two members".into());
    };
    damage(second)?;
    let long = OpenOptions::new().write(true).open(second)?;
    long.set_len(long.metadata()?.len() + LONGER)?;
    let nvme = dir.join("nvme.img");
    File::create_new(&nvme)?.set_len(64 << 20)?;
    // The sound case writes to both members, so it is the last.
    for (case, members) in [
        ("failing", &[first][..]),
        ("silent", &[first]),
        ("stuck", &[first]),
        ("sound", &[first, second]),
    ] {
        boot(vmm, kernel, &archive, &dir, &nvme, case, members)?;
        println!("{case}: passed");
    }
    for image in [first, second, &nvme] {
        fs::remove_file(image)?;
    }
    Ok(())
}

fn boot(
    vmm: &str,
    kernel: &str,
    archive: &Path,
    dir: &Path,
    nvme: &Path,
    case: &str,
    members: &[&PathBuf],
) -> Result<()> {
    let log = dir.join(format!("{case}.log"));
    let output = File::create_new(&log)?;
    let errors = output.try_clone()?;
    let mut command = Command::new(vmm);
    command
        .arg(kernel)
        .arg(archive)
        .arg(format!("console=ttyS0 panic=-1 td.health={case}"))
        .args(["--acpi", "--memory-mib", "512", "--disk-health", case])
        .args(["--install-bus", "nvme", "--install-target"])
        .arg(nvme);
    for member in members {
        command.arg("--sata-disk-rw").arg(member);
    }
    let mut child = Process(
        command
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn()?,
    );
    let end = Instant::now() + Duration::from_secs(360);
    let status = loop {
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            return Err(format!("td-vmm timed out; see {}", log.display()).into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut bytes = Vec::new();
    File::open(&log)?.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    if !status.success() || !text.lines().any(|line| line.trim() == PASS) {
        return Err(format!("the {case} case failed; see {}", log.display()).into());
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = if args == ["read-photo"] {
        read_photo()
    } else if std::process::id() == 1 {
        match guest() {
            Ok(()) => println!("{PASS}"),
            Err(error) => println!("TD-DISKS-HEALTH-FAIL: {error}"),
        }
        run("/td-init", &["poweroff", "-f"]).map(drop)
    } else {
        host(&args)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
