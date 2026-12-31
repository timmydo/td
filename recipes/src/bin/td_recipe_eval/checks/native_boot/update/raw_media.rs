//! `native-raw-media`: a USB stick read and written whole by the session's
//! user, each write after one trusted consent (td-disks/DESIGN.md, "Raw
//! reading" and "Raw writing"). The stick is an image of td-vmm's that the
//! check pulls out and puts back.

use super::super::{self as boot};
use super::{
    menu_row_matches, native, row_matches, Guest, Options, Result, APPROVE_ROW, BACKING_OFF,
    HOSTNAME_TOP, HOSTNAME_WAITING, NO_HOSTNAME_NOTICE, PROMPT_PITCH, ROLLBACK_TOP,
};
use crate::check_runner::RecipeCheckRunner;
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use td_engine::{fat, gpt};

const CHECK: &str = "native-raw-media";
const STICK: u64 = 64 << 20;
const SECTOR: u64 = 512;
/// The length of the image that is written: several steps of the writer
/// and no whole number of sectors.
const IMAGE: u64 = (5 << 20) + 77;
/// The first partition's start, behind the table: 1 MiB.
const START: u64 = 2048;
const LABEL: &str = "CAMERA";
/// What the prompt says of the stick as it was made.
const CAMERA: &str = "NOW ON IT: vfat CAMERA";
/// Tag 48's twelve rows with the time line, centred as the others are.
const TOP: usize = 164;
const APPROVED: &str = "DISK WRITE APPROVED";
const ALL_LOST: &str = "ALL DATA ON THIS DISK WILL BE LOST";
const AGAIN: &str = "The disk has no partition table now and must be written again";
/// Where the guest keeps its files, in the session user's home.
const HOME: &str = "/var/home/tester";

/// A stick with a GPT and one FAT filesystem that holds one file.
fn make_stick(path: &Path) -> Result<()> {
    let sectors = STICK / SECTOR;
    let last = gpt::last_usable_lba(SECTOR, sectors)?;
    let table = gpt::build(&gpt::Layout {
        sector_size: SECTOR,
        disk_sectors: sectors,
        disk_guid: gpt::Guid([0x5e; 16]),
        align_sectors: START,
        partitions: vec![gpt::Partition {
            type_guid: gpt::TYPE_LINUX_FS,
            unique_guid: gpt::Guid([0xa5; 16]),
            start_lba: START,
            end_lba: last,
            attributes: 0,
            name: "camera".into(),
        }],
    })?;
    let volume = fat::build(&fat::Volume {
        bytes_per_sector: 512,
        total_sectors: last + 1 - START,
        hidden_sectors: 2048,
        volume_id: 0x7d,
        label: LABEL.into(),
        sectors_per_cluster: None,
        root: vec![("PHOTO.TXT".into(), fat::Node::File(b"a photo\n"))],
    })?;
    let write = || -> std::io::Result<()> {
        let file = File::create_new(path)?;
        file.set_len(STICK)?;
        file.write_all_at(&table.primary, table.primary_offset)?;
        file.write_all_at(&table.backup, table.backup_offset)?;
        for extent in &volume.extents {
            file.write_all_at(&extent.bytes, START * SECTOR + extent.offset)?;
        }
        file.sync_all()
    };
    write().map_err(|e| format!("make the stick: {e}"))
}

/// The stick's first MiB, which holds its table and no filesystem.
fn table(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = vec![0; 1 << 20];
    File::open(path)
        .and_then(|file| file.read_exact_at(&mut bytes, 0))
        .map_err(|e| format!("read the stick's image: {e}"))?;
    Ok(bytes)
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

/// Run `probe` in the guest until a line of its output starts so.
fn until(guest: &mut Guest, probe: &str, wanted: &str, what: &str) -> Result<Vec<String>> {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let lines = guest.command(&format!("{probe} 2>&1 || true"))?;
        // The console's echo of the probe may hold the word, not start so.
        if lines.iter().any(|line| line.starts_with(wanted)) {
            return Ok(lines);
        }
        if Instant::now() >= end {
            return Err(format!("{what}: {lines:?}"));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// The stick's present name; a stick that was put back may have a new one.
fn name(guest: &mut Guest) -> Result<String> {
    let lines = until(
        guest,
        "for d in /sys/class/block/sd?; do test -e $d/size && echo TD-STICK=${d##*/}; done",
        "TD-STICK=",
        "the guest has no USB stick",
    )?;
    let names: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("TD-STICK="))
        .map(str::trim_end)
        .collect();
    match names.as_slice() {
        [name] => Ok((*name).into()),
        _ => Err(format!("expected one USB stick: {lines:?}")),
    }
}

/// `media-watch` or `media-serve` has the stick's filesystem mounted, and
/// the file on it is there.
fn mounted(guest: &mut Guest, when: &str) -> Result<()> {
    until(
        guest,
        &format!("cat /run/media/tester/{LABEL}/PHOTO.TXT"),
        "a photo",
        &format!("the stick is not mounted {when}"),
    )
    .map(drop)
}

/// A command that must fail, and the reason it must give.
fn refused(guest: &mut Guest, command: &str, why: &str) -> Result<()> {
    let lines = guest.command(&format!("({command}) 2>&1; echo TD-ENDED=$?"))?;
    let status = lines.iter().find_map(|line| line.strip_prefix("TD-ENDED="));
    if status.is_none_or(|status| boot::reports_marker(status, "0"))
        || !lines.iter().any(|line| line.contains(why))
    {
        return Err(format!("{command} was not refused as {why:?}: {lines:?}"));
    }
    println!("[{CHECK}] refused: {command}: {why}");
    Ok(())
}

/// A `td-disks write` in the background, once its question waits. While the
/// settings intake backs off after an unapproved request it is asked again.
fn ask(guest: &mut Guest, input: &str, arguments: &str, output: &str) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(420);
    loop {
        guest.command(&format!(
            "({input} | /bin/td-disks write {arguments}; echo TD-WRITE=$?) > {output} 2>&1 & true"
        ))?;
        let lines = settled(guest, output)?;
        if lines.iter().any(|line| line.contains("waits for you")) {
            return Ok(());
        }
        if !lines.iter().any(|line| line.contains(BACKING_OFF)) || Instant::now() >= end {
            return Err(format!("the write was not asked for: {lines:?}"));
        }
        thread::sleep(Duration::from_secs(10));
    }
}

/// The output once it has a question or an end.
fn settled(guest: &mut Guest, output: &str) -> Result<Vec<String>> {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let lines = guest.command(&format!("cat {output}"))?;
        if lines
            .iter()
            .any(|line| line.contains("waits for you") || line.starts_with("TD-WRITE="))
        {
            return Ok(lines);
        }
        if Instant::now() >= end {
            return Err(format!("the write neither asked nor ended: {lines:?}"));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Whether `pixels` ask for the write over exactly this disk.
fn prompt_shown(pixels: &[u8], stick: &str, holds: &str) -> Result<bool> {
    let disk = format!("DISK: {stick}, 0.0 GB, {STICK} BYTES");
    for (row, text) in [
        (0, "TD SECURE ATTENTION"),
        (1, "SESSION USER 1000"),
        (2, "WRITE AN IMAGE TO A REMOVABLE DISK"),
        (3, "REQUESTER UID 1000"),
        (4, &disk),
        (5, "MODEL: USB\\sstorage"),
        // Row 6 is the serial number, which td-vmm draws from its image.
        (7, holds),
        (8, ALL_LOST),
        (9, APPROVE_ROW),
        (10, "ESC: CANCEL"),
    ] {
        if !row_matches(pixels, TOP + row * PROMPT_PITCH, text)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The menu's `H` and the prompt for this write.
fn prompt(guest: &mut Guest, capture: &Path, stick: &str, holds: &str) -> Result<()> {
    for _ in 0..20 {
        open_menu(guest, capture)?;
        guest.key(&["h"])?;
        let mut shown = false;
        guest.screen_until(
            capture,
            Duration::from_secs(20),
            "the disk write's prompt",
            |pixels| {
                shown = prompt_shown(pixels, stick, holds)?;
                Ok(shown || menu_row_matches(pixels, 312, NO_HOSTNAME_NOTICE)?)
            },
        )?;
        if shown {
            println!("[{CHECK}] the prompt names {stick}, its size, its model and: {holds}");
            return Ok(());
        }
        guest.key(&["esc"])?;
        thread::sleep(Duration::from_secs(2));
    }
    Err("the disk write stayed unavailable".into())
}

/// The attention menu with a request waiting, whatever the count of
/// unapproved ones beside it.
fn open_menu(guest: &mut Guest, capture: &Path) -> Result<()> {
    guest.screen_until(
        capture,
        Duration::from_secs(20),
        "the attention screen closing",
        |pixels| {
            Ok(!menu_row_matches(pixels, 276, "TD SECURE ATTENTION")?
                && !row_matches(pixels, ROLLBACK_TOP, "TD SECURE ATTENTION")?
                && !row_matches(pixels, HOSTNAME_TOP, "TD SECURE ATTENTION")?
                && !row_matches(pixels, TOP, "TD SECURE ATTENTION")?)
        },
    )?;
    guest.key(&["ctrl", "alt", "esc"])?;
    guest
        .screen_until(
            capture,
            Duration::from_secs(20),
            "the menu with a request waiting",
            |pixels| {
                for slot in 0..super::MENU_SLOTS {
                    let top = super::menu_top(slot);
                    if super::menu_row_starts_with(pixels, top, HOSTNAME_WAITING)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            },
        )
        .map(drop)
}

/// While a question waits, the user has its ID from the writer's command
/// line. That neither shows root's records nor approves anything.
fn stranger(guest: &mut Guest, output: &str) -> Result<()> {
    let lines = guest.command(
        "for p in /proc/[0-9]*; do set -- $(tr '\\0' ' ' < $p/cmdline 2>/dev/null); \
         test \"$2\" = raw-write && echo TD-ID=$5; done; true",
    )?;
    let id = lines
        .iter()
        .find_map(|line| line.strip_prefix("TD-ID="))
        .map(|id| id.trim_end().to_owned())
        .ok_or_else(|| format!("no writer waits: {lines:?}"))?;
    refused(guest, "ls /run/td-disks/writes", "ermission denied")?;
    refused(
        guest,
        &format!("/bin/td-disks approve-write {id}"),
        "no such disk write waits",
    )?;
    let lines = guest.command(&format!("cat {output}"))?;
    if lines.iter().any(|line| line.starts_with("TD-WRITE=")) {
        return Err(format!("the write did not wait on: {lines:?}"));
    }
    Ok(())
}

/// Enter, and the notice that the writer took the approval.
fn approve(guest: &mut Guest, capture: &Path) -> Result<()> {
    guest.approve()?;
    guest.screen_until(
        capture,
        Duration::from_secs(60),
        "the write's approval",
        |pixels| menu_row_matches(pixels, 312, APPROVED),
    )?;
    guest.key(&["esc"])
}

/// How a write ended: whether it succeeded, and what it said.
fn ended(guest: &mut Guest, output: &str) -> Result<(bool, Vec<String>)> {
    let end = Instant::now() + Duration::from_secs(300);
    loop {
        let lines = guest.command(&format!("cat {output}"))?;
        if let Some(status) = lines.iter().find_map(|line| line.strip_prefix("TD-WRITE=")) {
            return Ok((boot::reports_marker(status, "0"), lines));
        }
        if Instant::now() >= end {
            return Err(format!("the write did not end: {lines:?}"));
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// A write that must end with `wanted`, well or not.
fn ends(guest: &mut Guest, output: &str, well: bool, wanted: &str) -> Result<()> {
    let (success, lines) = ended(guest, output)?;
    if success != well || !lines.iter().any(|line| line.contains(wanted)) {
        return Err(format!("the write did not end with {wanted:?}: {lines:?}"));
    }
    println!("[{CHECK}] the write's end: {wanted}");
    Ok(())
}

fn port(guest: &mut Guest, word: &str) -> Result<()> {
    let end = guest.exchange_deadline()?;
    guest.input.usb_port(word.as_bytes(), end)
}

fn replace_stick(guest: &mut Guest) -> Result<()> {
    port(guest, "detach")?;
    thread::sleep(Duration::from_secs(1));
    port(guest, "attach")
}

/// The whole check on a booted guest.
fn drive(guest: &mut Guest, options: &Options, stick: &Path) -> Result<()> {
    let capture = options.work.join("raw.ppm");
    let old = format!("{HOME}/old.img");
    let new = format!("{HOME}/new.img");
    let original = table(stick)?;
    let sda = name(guest)?;
    mounted(guest, "after the boot")?;

    // The system's disk, a part of a disk and a volume that is in use.
    refused(
        guest,
        "/bin/td-disks read vda > /dev/null",
        "vda is not removable media",
    )?;
    refused(
        guest,
        "echo x | /bin/td-disks write vda",
        "vda is not removable media",
    )?;
    refused(
        guest,
        &format!("echo x | /bin/td-disks write {sda}1"),
        &format!("{sda}1 is a partition"),
    )?;
    guest.command(&format!(
        "(cd /run/media/tester/{LABEL} && exec sleep 600) & echo $! > {HOME}/holder"
    ))?;
    refused(
        guest,
        &format!("echo x | /bin/td-disks write {sda}"),
        &format!("{LABEL} is in use"),
    )?;
    guest.command(&format!("kill $(cat {HOME}/holder)"))?;
    mounted(guest, "after a refusal")?;
    refused(
        guest,
        &format!("/bin/td-disks write {sda} < /dev/null"),
        "nothing was written",
    )?;
    // No node is the user's, whatever was asked.
    refused(guest, &format!("cat /dev/{sda}"), "ermission denied")?;

    guest.command(&format!("/bin/td-disks read {sda} > {old}"))?;
    guest.scalar(&format!("echo TD-SIZE=$(wc -c < {old})"), |line| {
        boot::reports_marker(line, &format!("TD-SIZE={STICK}"))
    })?;
    mounted(guest, "after a read")?;
    println!("[{CHECK}] {STICK} bytes were read and the stick was mounted again");
    guest.command(&format!(
        "cat /bin/td-compositor /bin/td-authd | head -c {IMAGE} > {new} && test $(wc -c < {new}) = {IMAGE}"
    ))?;

    // The stick is exchanged while the prompt shows it.
    let first = format!("{HOME}/first");
    ask(guest, &format!("cat {new}"), &sda, &first)?;
    stranger(guest, &first)?;
    prompt(guest, &capture, &sda, CAMERA)?;
    replace_stick(guest)?;
    guest.approve()?;
    ends(guest, &first, false, "exchanged; nothing was written")?;
    if table(stick)? != original {
        return Err("an approval for another stick wrote to this one".into());
    }
    let sda = name(guest)?;
    mounted(guest, "after the exchange")?;
    guest.key(&["esc"])?;

    // An approved write, and the same bytes back.
    let second = format!("{HOME}/second");
    ask(guest, &format!("cat {new}"), &sda, &second)?;
    prompt(guest, &capture, &sda, CAMERA)?;
    approve(guest, &capture)?;
    ends(guest, &second, true, "read back and compared")?;
    guest.command(&format!(
        "/bin/td-disks read {sda} > {HOME}/back.img; test \"$(head -c {IMAGE} {HOME}/back.img | sha256sum)\" = \"$(sha256sum < {new})\" && rm {HOME}/back.img"
    ))?;
    println!("[{CHECK}] the image was written and the same bytes were read back");

    // The stick is pulled out while more of the image is still to come.
    let third = format!("{HOME}/third");
    ask(
        guest,
        &format!("(cat {new}; until test -e {HOME}/go; do sleep 1; done; cat {new})"),
        &sda,
        &third,
    )?;
    prompt(guest, &capture, &sda, "NOW ON IT: nothing td knows")?;
    approve(guest, &capture)?;
    thread::sleep(Duration::from_secs(3));
    port(guest, "detach")?;
    thread::sleep(Duration::from_secs(1));
    guest.command(&format!("touch {HOME}/go"))?;
    ends(guest, &third, false, AGAIN)?;
    if !zero(&table(stick)?) {
        return Err("a write that ended early left the stick's first MiB".into());
    }

    // It is written again at once. The new table is known without a replug.
    port(guest, "attach")?;
    let sda = name(guest)?;
    let fourth = format!("{HOME}/fourth");
    ask(guest, &format!("cat {old}"), &sda, &fourth)?;
    prompt(guest, &capture, &sda, "NOW ON IT: nothing td knows")?;
    approve(guest, &capture)?;
    ends(guest, &fourth, true, "read back and compared")?;
    if table(stick)? != original {
        return Err("the stick's first contents did not come back".into());
    }
    mounted(guest, "after its contents were written back")?;

    // A no leaves the stick as it was, mounted again.
    let fifth = format!("{HOME}/fifth");
    ask(guest, &format!("cat {new}"), &sda, &fifth)?;
    prompt(guest, &capture, &sda, CAMERA)?;
    guest.decline()?;
    ends(guest, &fifth, false, "not approved; nothing was written")?;
    mounted(guest, "after a no")?;
    if table(stick)? != original {
        return Err("a write that was declined changed the stick".into());
    }
    for (command, marker) in [
        (
            "echo TD-WRITES=$(ls -ld /run/td-disks/writes | cut -c1-10)",
            "TD-WRITES=drwx------",
        ),
        (
            "echo TD-STAGING=$(ls -ld /run/td-disks/staging | cut -c1-10)",
            "TD-STAGING=drwx------",
        ),
        (
            "echo TD-MEDIA=$(ls -ld /run/td-disks/media | cut -c1-10)",
            "TD-MEDIA=srw-------",
        ),
    ] {
        guest.scalar(command, |line| boot::reports_marker(line, marker))?;
    }
    Ok(())
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<()> {
    println!("[{CHECK}] building the system image");
    let (kernel, selector_template, deployment) = boot::build_system(runner)?;
    let (mkfs, btrfs) = boot::build_btrfs_tools(runner)?;
    let identity = boot::RunVolume::generate()?;
    let scratch = boot::release_delivery::fixture_temp::TempDir::new("td-raw-media")
        .map_err(|e| format!("create the fixture: {e}"))?;
    let selector = boot::provision_selector(
        runner.admission,
        &selector_template,
        scratch.path(),
        &identity,
    )?;
    let disk = scratch.path().join("volume.btrfs");
    boot::create_persistent_volume_layout(
        &deployment,
        &mkfs,
        &btrfs,
        &disk,
        boot::VolumeLayout::Rollback,
        false,
        &identity,
        boot::TestProbes::NONE,
        boot::VolumePurpose::Fixture,
        None,
        None,
        None,
    )?;
    let stick = scratch.path().join("stick.img");
    make_stick(&stick)?;
    let work = scratch.path().join("w");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&work)
        .map_err(|e| format!("create oracle directory: {e}"))?;
    let options = Options {
        kernel,
        selector,
        disk,
        work,
        timeout: Duration::from_secs(3600),
        profile: native::Profile::Fixture,
        failing: None,
        stick: Some(stick.clone()),
    };
    let deadline = Instant::now()
        .checked_add(options.timeout)
        .ok_or("oracle deadline overflow")?;
    let run = || -> Result<()> {
        let mut guest = native::Desktop::boot(
            runner.admission,
            vmm,
            &options,
            1,
            deadline,
            native::Link::Isolated,
            |_| Ok(()),
        )?;
        if let Err(error) = drive(&mut guest, &options, &stick) {
            // Root's side of the story, for the kept serial log.
            let _ = guest.command("cat /var/log/svc/media.log; ls -l /run/td-disks");
            return Err(error);
        }
        guest.stop()
    };
    if let Err(error) = run() {
        let keep = runner.scratch_dir().join("raw-media");
        if fs::create_dir_all(&keep).is_ok() {
            for name in ["serial-1.log", "vmm-1.log", "raw.ppm"] {
                let _ = fs::copy(options.work.join(name), keep.join(name));
            }
            eprintln!("[{CHECK}] evidence kept in {}", keep.display());
        }
        return Err(error);
    }
    println!(
        "[{CHECK}] PASS (KVM): a stick was read whole and written after one approval, \
         with the same bytes read back; the system's disk, a volume in use, a stick \
         exchanged under the prompt and a declined write were refused; a stick pulled out \
         during its write was left without a table and written again"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stick_has_a_table_and_a_labelled_filesystem() {
        let dir = td_fs_temp();
        let path = dir.path().join("stick.img");
        make_stick(&path).unwrap();
        let table = table(&path).unwrap();
        assert_eq!(&table[512..520], b"EFI PART");
        let mut sector = [0; 512];
        File::open(&path)
            .unwrap()
            .read_exact_at(&mut sector, START * SECTOR)
            .unwrap();
        assert_eq!(&sector[71..82], b"CAMERA     ");
        assert!(!zero(&table) && zero(&table[34 * 512..]));
    }

    fn td_fs_temp() -> boot::release_delivery::fixture_temp::TempDir {
        boot::release_delivery::fixture_temp::TempDir::new("td-raw-stick").unwrap()
    }

    /// The oracle can draw what it looks for in the prompt.
    #[test]
    fn every_character_of_the_prompt_has_a_glyph() {
        for text in [
            "DISK: sda, 0.0 GB, 67108864 BYTES",
            "MODEL: USB\\sstorage",
            CAMERA,
            "NOW ON IT: nothing td knows",
            ALL_LOST,
        ] {
            for character in text.bytes() {
                super::super::ascii_pixel(character, 0, 0).unwrap();
            }
        }
    }

    /// The prompt's rows are those td-authd's description draws.
    #[test]
    fn the_prompt_is_read_for_its_disk() {
        let consent = include_str!("../../../../../../../td-authd/src/consent.rs");
        for text in [
            "WRITE AN IMAGE TO A REMOVABLE DISK",
            "NOW ON IT: {holds}",
            ALL_LOST,
        ] {
            assert!(consent.contains(text), "{text}");
        }
        assert!(
            include_str!("../../../../../../../td-compositor/src/attention.rs")
                .contains(&format!("\"{APPROVED}\""))
        );
    }
}
