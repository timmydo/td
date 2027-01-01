//! `native-install-beside-raid`: td installed from a USB stick on a machine
//! that already holds two SATA disks with one Btrfs RAID1, whose data must
//! survive. The wizard lists all three disks and only the chosen one is
//! written; the installed system starts beside the other two, and
//! `td-disks add`, approved on the screen, mounts them now and at every
//! start (td-disks/DESIGN.md, "Mounting"). One RAID is on whole disks, has
//! xxhash64 checksums and is as an older system made it, with its free space
//! in cache files; the other is in partitions and has crc32c.

#[path = "../../../../../../../td-disks/fixtures/raid1.rs"]
mod raid1;

use super::super::{self as boot, live};
use super::{
    native, row_matches, Guest, Options, Result, APPROVE_ROW, HOSTNAME_WAITING, NO_HOSTNAME_NOTICE,
    PROMPT_PITCH,
};
use crate::check_runner::RecipeCheckRunner;
use crate::sha256::{to_base16, Sha256};
use raid1::{Layout, Space, Sums};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::{Duration, Instant};

const CHECK: &str = "native-install-beside-raid";
const UUID: &str = "6b1f0c52-83de-4c0a-9d5e-2f7a1c94e0b7";
const NAME: &str = "raid";
const LETTER: &str = "kept since before td";
const ADDED: &str = "written by td";
/// For the volumes' start, which waits for no disk.
const SETTLE: Duration = Duration::from_secs(120);
/// The volume prompt's twelve rows with the time line, centred.
const TOP: usize = 144;

/// Files as the old system's first user left them. The checksums of all
/// their sectors must fit one leaf, at eight bytes each.
fn files(dir: &Path) -> Result<()> {
    let photos: Vec<u8> = (0..3u32 << 19).flat_map(u32::to_le_bytes).collect();
    fs::create_dir_all(dir.join("photos"))
        .and_then(|()| fs::write(dir.join("letter.txt"), format!("{LETTER}\n")))
        .and_then(|()| fs::write(dir.join("photos/all.bin"), photos))
        .map_err(|e| format!("make the old files: {e}"))
}

/// Of every written MiB and where it lies: most of a disk is a hole.
fn digest(path: &Path) -> Result<String> {
    let hash = || -> std::io::Result<String> {
        let disk = fs::File::open(path)?;
        let length = disk.metadata()?.len();
        let mut hash = Sha256::new();
        let mut part = vec![0; 1 << 20];
        for at in (0..length).step_by(part.len()) {
            let left = usize::try_from(length - at).unwrap_or(usize::MAX);
            let part = part.get_mut(..left.min(1 << 20)).unwrap_or_default();
            disk.read_exact_at(part, at)?;
            if part.iter().any(|byte| *byte != 0) {
                hash.update(&at.to_le_bytes());
                hash.update(part);
            }
        }
        Ok(to_base16(&hash.finalize()))
    };
    hash().map_err(|e| format!("hash {}: {e}", path.display()))
}

fn digests(disks: &[PathBuf]) -> Result<Vec<String>> {
    disks.iter().map(|disk| digest(disk)).collect()
}

/// The disks hold what they held.
fn untouched(disks: &[PathBuf], before: &[String], when: &str) -> Result<()> {
    if digests(disks)? != before {
        return Err(format!("the RAID's disks were changed {when}"));
    }
    println!("[{CHECK}] both of the RAID's disks are unchanged {when}");
    Ok(())
}

/// One start of the installed disk with these beside it, up to the prompt
/// of its user's shell on the serial line and the end of `mount-all`, which
/// nothing in the boot waits for.
fn start<'a>(
    runner: &'a RecipeCheckRunner,
    vmm: &Path,
    options: &mut Options,
    beside: &[&Path],
    pass: u64,
) -> Result<Guest<'a>> {
    let native::Profile::Installed(installed) = &mut options.profile else {
        return Err("the guest is no installed disk".into());
    };
    installed.beside = beside.iter().map(PathBuf::from).collect();
    let deadline = Instant::now()
        .checked_add(options.timeout)
        .ok_or("oracle deadline overflow")?;
    let mut greeted = false;
    let greeter = |line: &str| line.contains(boot::GREETER_MARKER);
    let mut guest = native::Desktop::boot(
        runner.admission,
        vmm,
        options,
        pass,
        deadline,
        native::Link::Isolated,
        |line| {
            greeted |= greeter(line);
            Ok(())
        },
    )?;
    if !greeted {
        guest.until(boot::serial_shell::SHELL_TIMEOUT, |line| {
            Ok(greeter(line).then_some(()))
        })?;
    }
    volumes_settled(&mut guest)?;
    println!(
        "[{CHECK}] start {pass}: the installed system is healthy beside {} further disks",
        beside.len()
    );
    Ok(guest)
}

/// Wait until the report `mount-all` publishes has no row that still mounts.
fn volumes_settled(guest: &mut Guest) -> Result<()> {
    let end = Instant::now() + SETTLE;
    loop {
        let lines = guest.command(
            "test -e /run/td-disks/status && \
             ! grep -q ': mounting$' /run/td-disks/status; echo TD-VOLUMES=$?",
        )?;
        if lines
            .iter()
            .any(|line| boot::reports_marker(line, "TD-VOLUMES=0"))
        {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err("the volumes' start did not end".into());
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn status(guest: &mut Guest) -> Result<Vec<String>> {
    let lines = guest.command("/bin/td-disks status 2>&1 || true")?;
    for line in &lines {
        println!("[{CHECK}] status: {line}");
    }
    Ok(lines)
}

/// Whether the guest has the RAID mounted, by the kernel's own table.
fn mounted(guest: &mut Guest) -> Result<bool> {
    let lines = guest.command(&format!(
        "echo TD-MOUNTS=$(grep -c ' /mnt/{NAME} btrfs ' /proc/mounts)"
    ))?;
    let reports = |count: &str| {
        lines
            .iter()
            .any(|line| boot::reports_marker(line, &format!("TD-MOUNTS={count}")))
    };
    match (reports("0"), reports("1")) {
        (true, false) => Ok(false),
        (false, true) => Ok(true),
        _ => Err(format!("the mounts are not told: {lines:?}")),
    }
}

/// The old files are there with the bytes they had, and are the user's, on
/// a filesystem whose checksums the kernel says are these.
fn readable(guest: &mut Guest, photos: &str, sums: Sums) -> Result<()> {
    let sums = sums.name();
    guest.command(&format!(
        "grep -q '^{sums} ' /sys/fs/btrfs/{UUID}/checksum && \
         test \"$(cat /mnt/{NAME}/letter.txt)\" = '{LETTER}' && \
         test \"$(stat -c %u:%g:%a /mnt/{NAME}/letter.txt)\" = 1000:1000:644 && \
         test \"$(sha256sum < /mnt/{NAME}/photos/all.bin | cut -c1-64)\" = {photos}"
    ))?;
    println!("[{CHECK}] the RAID's old files are readable with their bytes and {sums} checksums");
    Ok(())
}

/// Whether `pixels` ask to mount this filesystem at every start.
fn prompt_shown(pixels: &[u8]) -> Result<bool> {
    let volume = format!("VOLUME: {NAME}");
    let uuid = format!("UUID: {UUID}");
    for (row, text) in [
        "TD SECURE ATTENTION",
        "SESSION USER 1000",
        "CHANGE EXTRA VOLUMES",
        "REQUESTER UID 1000",
        &volume,
        &uuid,
        "MOUNTS BTRFS AT /MNT AT EVERY BOOT",
        "NO PROGRAMS; NO SETUID; NO DEVICES",
        "FILES KEEP THEIR DISK OWNERS",
        "ANY DISK WITH THIS UUID MOUNTS",
        APPROVE_ROW,
        "ESC: CANCEL",
    ]
    .iter()
    .enumerate()
    {
        if !row_matches(pixels, TOP + row * PROMPT_PITCH, text)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `td-disks add` as the installed system's user, and Enter on its prompt.
fn add(guest: &mut Guest, capture: &Path) -> Result<()> {
    let output = format!("/var/home/{}/add", live::USERNAME);
    guest.command(&format!(
        "(/bin/td-disks add {NAME} {UUID} btrfs; echo TD-ADD=$?) > {output} 2>&1 & true"
    ))?;
    let mut asked = false;
    for _ in 0..20 {
        guest.hostname_menu(capture, HOSTNAME_WAITING)?;
        guest.key(&["h"])?;
        guest.screen_until(
            capture,
            Duration::from_secs(20),
            "the volume's prompt",
            |pixels| {
                asked = prompt_shown(pixels)?;
                Ok(asked || super::menu_row_matches(pixels, 312, NO_HOSTNAME_NOTICE)?)
            },
        )?;
        if asked {
            break;
        }
        guest.key(&["esc"])?;
        thread::sleep(Duration::from_secs(2));
    }
    if !asked {
        return Err("the volume change stayed unavailable".into());
    }
    guest.approve()?;
    let end = Instant::now() + Duration::from_secs(120);
    let lines = loop {
        let lines = guest.command(&format!("cat {output}"))?;
        if lines.iter().any(|line| line.starts_with("TD-ADD=")) {
            break lines;
        }
        if Instant::now() >= end {
            return Err(format!("the volume change did not end: {lines:?}"));
        }
        thread::sleep(Duration::from_secs(1));
    };
    if !lines
        .iter()
        .any(|line| boot::reports_marker(line, "TD-ADD=0"))
    {
        return Err(format!("the volume was not added: {lines:?}"));
    }
    guest.key(&["esc"])
}

/// The kernel keeps the free space where it was. For cache files, write
/// enough for a block group of over 100 MiB, as smaller ones get none, and
/// then once more: a cache is written in the second commit after its group.
fn keeps_space(guest: &mut Guest, space: Space) -> Result<()> {
    match space {
        Space::Tree => guest
            .command("grep ' /mnt/raid btrfs ' /proc/mounts | grep -q ',space_cache=v2,'")
            .map(drop),
        Space::Cache => guest
            .command(
                "grep ' /mnt/raid btrfs ' /proc/mounts | grep -q ',space_cache,' && \
                 (for n in 1 2 3; do \
                 head -c 33554432 /dev/zero > /mnt/raid/fill-$n && sync || exit 1; done)",
            )
            .map(drop),
    }?;
    println!("[{CHECK}] the RAID is mounted with its free space in a {space:?}");
    Ok(())
}

/// The whole check for members that lie on their disks as `layout` says,
/// have checksums in `sums` and their free space in `space`.
fn check(
    runner: &RecipeCheckRunner,
    vmm: &Path,
    release: &live::Release,
    mkfs: &Path,
    dir: &Path,
    (layout, sums, space): (Layout, Sums, Space),
) -> Result<()> {
    println!(
        "[{CHECK}] {layout:?} disks, {} checksums, free space in a {space:?}",
        sums.name()
    );
    let old = dir.join("old");
    files(&old)?;
    let photos = crate::sha256::sha256_file(&old.join("photos/all.bin"))
        .map_err(|e| format!("hash the photos: {e}"))?;
    let disks = raid1::make(mkfs, UUID, &old, dir, layout, (sums, space))?;
    let [first, second] = disks.as_slice() else {
        return Err("a RAID1 has two disks".into());
    };
    let before = digests(&disks)?;
    let installed = live::install_beside(runner, vmm, release, dir, &disks, CHECK)?;
    untouched(&disks, &before, "after the installation")?;

    let work = dir.join("w");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .map_err(|e| format!("create oracle directory: {e}"))?;
    let capture = work.join("add.ppm");
    let mut options = Options {
        kernel: PathBuf::new(),
        selector: PathBuf::new(),
        disk: installed,
        work,
        timeout: Duration::from_secs(1800),
        profile: native::Profile::Installed(native::Installed {
            code: release.code.clone(),
            vars: release.vars.clone(),
            beside: Vec::new(),
        }),
        failing: None,
        stick: None,
    };

    let mut guest = start(runner, vmm, &mut options, &[first, second], 1)?;
    if mounted(&mut guest)? {
        return Err("the RAID was mounted before anyone asked".into());
    }
    status(&mut guest)?;
    untouched(&disks, &before, "beside the running system")?;
    add(&mut guest, &capture)?;
    if !mounted(&mut guest)? {
        return Err("the added RAID is not mounted".into());
    }
    status(&mut guest)?;
    readable(&mut guest, &photos, sums)?;
    guest.command(&format!("echo '{ADDED}' > /mnt/{NAME}/new.txt && sync"))?;
    keeps_space(&mut guest, space)?;
    guest.finish_release()?;
    if space == Space::Cache {
        for disk in &disks {
            let count = raid1::cached(disk, sums)?;
            if count == 0 {
                return Err("the kernel wrote no free space cache".into());
            }
            println!("[{CHECK}] {count} block groups have a free space cache in a file");
        }
    }

    // The disks may have changed places, and so their names.
    let mut guest = start(runner, vmm, &mut options, &[second, first], 2)?;
    if !mounted(&mut guest)? {
        status(&mut guest)?;
        return Err("the RAID is not mounted after a start".into());
    }
    status(&mut guest)?;
    readable(&mut guest, &photos, sums)?;
    keeps_space(&mut guest, space)?;
    guest.command(&format!("test \"$(cat /mnt/{NAME}/new.txt)\" = '{ADDED}'"))?;
    // The same add again takes what is mounted for what it asks.
    add(&mut guest, &capture)?;
    if !mounted(&mut guest)? {
        return Err("the RAID is not mounted after the same add again".into());
    }
    println!("[{CHECK}] the RAID came back by itself with what was written to it");
    guest.finish_release()?;

    // One disk is away: the system starts, and says why nothing is there.
    let left = digests(&disks)?;
    let mut guest = start(runner, vmm, &mut options, &[second], 3)?;
    if mounted(&mut guest)? {
        return Err("half of the RAID was mounted".into());
    }
    let lines = status(&mut guest)?;
    if !lines
        .iter()
        .any(|line| line.contains("/mnt/raid: not mounted: incomplete"))
    {
        return Err(format!("the status does not say why: {lines:?}"));
    }
    guest.finish_release()?;
    untouched(&disks, &left, "by a start without one of them")
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<()> {
    println!("[{CHECK}] building the system and its medium");
    let (mkfs, _) = boot::build_btrfs_tools(runner)?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let scratch = boot::Scratch {
        dir: boot::create_scratch_dir(runner.scratch_dir(), &SEQ)?,
    };
    let release = live::release(runner, &scratch.dir)?;
    for (layout, sums, space) in [
        (Layout::Whole, Sums::Xxhash64, Space::Cache),
        (Layout::Partitioned, Sums::Crc32c, Space::Tree),
    ] {
        let dir = scratch.dir.join(format!("{layout:?}"));
        fs::create_dir(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        check(runner, vmm, &release, &mkfs, &dir, (layout, sums, space))?;
        fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e}", dir.display()))?;
    }
    println!(
        "[{CHECK}] PASS (KVM): td was installed from a USB stick beside a two-disk Btrfs \
         RAID1 without a write to it; the added RAID was mounted after one approval and \
         again by itself with its disks exchanged; without one disk the system started; \
         with crc32c, and with xxhash64 checksums and its free space in cache files"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// td-disks answers before td-authd ends it, and gives up on a slow
    /// volume before td-svc ends it.
    #[test]
    fn each_wait_is_inside_the_one_around_it() {
        let runtime = include_str!("../../../../../../../td-disks/src/runtime.rs");
        assert!(runtime.contains("const ANSWER: Duration = Duration::from_secs(45);"));
        assert!(runtime.contains("const BOOT: Duration = Duration::from_secs(30 * 60);"));
        assert!(
            include_str!("../../../../../../../td-authd/src/set_hostname.rs")
                .contains("const VOLUME_APPLY: Duration = Duration::from_secs(60);")
        );
        let system = include_str!("../../../../../recipes/system-x86-64.rs");
        assert!(system.contains(
            "exec=/bin/td-disks mount-all\\n\\\n         \
             after=td-firstboot\\n\\\n         timeout=2400\\n"
        ));
    }

    /// The prompt's rows are those td-disks describes a change with.
    #[test]
    fn the_prompt_is_read_for_its_volume() {
        let setting = include_str!("../../../../../../../td-disks/src/setting.rs");
        for text in [
            "NO PROGRAMS; NO SETUID; NO DEVICES",
            "FILES KEEP THEIR DISK OWNERS",
            "ANY DISK WITH THIS UUID MOUNTS",
        ] {
            assert!(setting.contains(text), "{text}");
        }
        assert!(include_str!("../../../../../../../td-authd/src/consent.rs")
            .contains("\"CHANGE EXTRA VOLUMES\""));
    }
}
