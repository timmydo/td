#![deny(unsafe_code)]

mod health_sys;

use std::io::Write;
use td_disks::data::Data;
use td_disks::health;
use td_disks::media;
use td_disks::raw;
use td_disks::runtime::{self, Places};
use td_disks::setting::{Change, Uuid, WRITES};

const USAGE: &str = "usage: td-disks [status | add NAME UUID btrfs|ext4 [--exec] | remove NAME \
     | media [list | mount DEVICE | unmount NAME | eject NAME] | read DISK > FILE \
     | write DISK [--size BYTES] < IMAGE]";

/// The disk an argument names, as `sdc` or `/dev/sdc`.
fn disk(argument: &str) -> Result<&str, String> {
    let name = argument.strip_prefix("/dev/").unwrap_or(argument);
    if td_disks_model::media::media_name(name) {
        Ok(name)
    } else {
        Err(raw::told(format_args!("{argument} is not removable media")))
    }
}

/// A whole disk to standard output.
fn read(argument: &str) -> Result<(), String> {
    use std::io::IsTerminal;
    let name = disk(argument)?;
    let mut out = std::io::stdout().lock();
    if out.is_terminal() {
        return Err(raw::told(format_args!(
            "a disk's bytes do not belong on a terminal: td-disks read {name} > FILE"
        )));
    }
    let mut progress = raw::Progress::new();
    let done = raw::read::fetch(
        std::path::Path::new(media::SOCKET),
        name,
        &mut out,
        &mut progress,
    );
    drop(progress);
    let bytes = done?;
    writeln!(std::io::stderr(), "td-disks: read {name}, {bytes} bytes")
        .map_err(|e| raw::told(format_args!("{e}")))
}

/// Standard input over a whole disk.
fn write(argument: &str, size: Option<&str>) -> Result<(), String> {
    use std::io::{IsTerminal, Seek};
    use std::os::fd::AsFd;
    let name = disk(argument)?;
    let size = match size.map(str::parse::<u64>) {
        None => None,
        Some(Ok(size)) if size > 0 => Some(size),
        _ => return Err(raw::told(format_args!("--size takes a number of bytes"))),
    };
    let input = std::io::stdin();
    if input.is_terminal() {
        return Err(raw::told(format_args!(
            "a terminal has no image: td-disks write {name} < IMAGE"
        )));
    }
    let mut input = std::fs::File::from(
        input
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| raw::told(format_args!("standard input: {e}")))?,
    );
    // Only a file knows how much is left of it.
    let length = input
        .metadata()
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|metadata| Some(metadata.len().saturating_sub(input.stream_position().ok()?)));
    let mut progress = raw::Progress::new();
    let done = raw::write::send(
        std::path::Path::new(media::SOCKET),
        name,
        raw::write::Source {
            input,
            length,
            size,
        },
        |id| {
            std::process::Command::new("/bin/td-authd")
                .args(["disk-write", id])
                .stdin(std::process::Stdio::null())
                .spawn()
        },
        &mut progress,
    );
    drop(progress);
    let done = done?;
    let mut out = std::io::stdout().lock();
    let said = (|| {
        writeln!(
            out,
            "written: {} bytes on {name}, read back and compared",
            done.bytes
        )?;
        if done.filled > 0 {
            writeln!(
                out,
                "the image ends inside a block; {} zero bytes fill it",
                done.filled
            )?;
        }
        if !done.read {
            writeln!(
                out,
                "the new partitions show once {name} was pulled out and put in again"
            )?;
        }
        writeln!(out, "before you pull it out: td-disks media eject {name}")
    })();
    said.map_err(|e| raw::told(format_args!("{e}")))
}

/// The child of `media-serve` that writes.
fn write_child(name: &str, sequence: &str, id: &str) -> Result<(), String> {
    use raw::write;
    let sys = std::path::Path::new("/sys/class/block");
    let dev = std::path::Path::new("/dev");
    let id = td_disks::setting::write_id(id)
        .ok_or_else(|| raw::told(format_args!("invalid write ID")))?;
    let worker = std::path::Path::new("/bin/td-disks");
    let ready = claim(name, sequence, true).and_then(|disk| {
        let shown = write::Shown::of(sys, dev, name, |device| {
            media::identify_by_worker(worker, media::IDENTIFY_DEADLINE, device)
        })?;
        Ok((disk, shown))
    });
    let node = raw::under(dev, name);
    write::serve(
        &raw::connection()?,
        ready,
        (name, &id),
        &write::Wait::new(std::path::Path::new(WRITES), &id),
        || {
            std::process::Command::new("/bin/td-init")
                .arg("reread-partitions")
                .arg(&node)
                .stdin(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        },
    )
    .map_err(|stop| raw::told(format_args!("write {name}: {stop}")))
}

/// A child's claim of the disk `media-serve` admitted.
fn claim(name: &str, sequence: &str, write: bool) -> Result<raw::Disk, raw::Stop> {
    raw::Disk::claim(
        std::path::Path::new("/sys/class/block"),
        std::path::Path::new("/dev"),
        name,
        sequence.parse().map_err(|_| raw::Stop::Exchanged)?,
        write,
    )
}

fn request(change: &Change) -> Result<(), String> {
    let mut args = vec!["volume".to_string()];
    args.extend(change.words());
    let places = Places::system();
    let before = runtime::published(&places);
    let status = std::process::Command::new("/bin/td-authd")
        .args(&args)
        .status()
        .map_err(|e| e.to_string())?;
    let name = change.name();
    let told = runtime::status(&places).unwrap_or_default();
    if !status.success() {
        // A change that was declined, or found the lock taken, tells nothing.
        let why = runtime::refusal(&told, name).filter(|_| runtime::published(&places) != before);
        return Err(why.unwrap_or("volume change did not complete").into());
    }
    if runtime::still_mounting(&told, name) {
        let _ = writeln!(
            std::io::stdout(),
            "{name} is saved and still mounts, which can take minutes on a large disk; \
             td-disks status says when it is there"
        );
    }
    Ok(())
}

fn media_request(request: &str) -> Result<(), String> {
    let reply = media::ask(std::path::Path::new(media::SOCKET), request)?;
    if let Some(error) = reply.strip_prefix("error ") {
        return Err(error.trim_end().to_string());
    }
    let text = reply
        .strip_prefix("ok\n")
        .or_else(|| reply.strip_prefix("ok "))
        .unwrap_or(&reply);
    std::io::stdout()
        .write_all(text.as_bytes())
        .map_err(|e| e.to_string())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let places = Places::system();
    match words.as_slice() {
        ["--help"] | ["-h"] => writeln!(std::io::stdout(), "{USAGE}").map_err(|e| e.to_string()),
        [] | ["status"] => {
            // The disks' health is told also where there are no volumes.
            let volumes = runtime::status(&places);
            let mut out = std::io::stdout();
            out.write_all(volumes.as_deref().unwrap_or_default().as_bytes())
                .and_then(|()| health::status(&health::Places::system(), &mut out))
                .map_err(|e| raw::told(format_args!("{e}")))?;
            volumes.map(drop)
        }
        [health::SERVE] => health::serve(&health::Places::system()),
        [health::READ, name, sequence] => health::read(
            &health::Places::system(),
            (name, sequence),
            health_sys::Disk,
            &mut std::io::stdout(),
        ),
        ["mount-all"] => runtime::mount_all(&places),
        ["server-data", uuid, at, owner] => {
            let data = Data {
                uuid: Uuid::parse(uuid)?,
                at: std::path::Path::new(at),
                owner: owner
                    .parse()
                    .map_err(|_| "server-data UUID DIR OWNER_UID")?,
            };
            data.mount(&places)
        }
        ["apply", rest @ ..] => runtime::apply(&places, &Change::parse(rest)?),
        ["add", name, uuid, kind] => request(&Change::parse(&["add", name, uuid, kind, "data"])?),
        ["add", name, uuid, kind, "--exec"] => {
            request(&Change::parse(&["add", name, uuid, kind, "exec"])?)
        }
        ["remove", name] => request(&Change::parse(&["remove", name])?),
        ["media"] => media_request("list"),
        ["media", verb @ ("list" | "mount" | "unmount" | "eject"), rest @ ..] => {
            let mut words = vec![*verb];
            words.extend(rest);
            media_request(&words.join(" "))
        }
        ["media-serve", owner] => {
            let owner: u32 = owner.parse().map_err(|_| "media-serve OWNER_UID")?;
            media::Serve::system(owner)?.serve()
        }
        [media::IDENTIFY_VERB] => media::identify_stdin(),
        ["read", name] => read(name),
        ["write", name] => write(name, None),
        ["write", name, "--size", size] | ["write", "--size", size, name] => {
            write(name, Some(size))
        }
        [raw::write::VERB, name, sequence, id] => write_child(name, sequence, id),
        [raw::write::APPROVE, id] => raw::write::approve(std::path::Path::new(WRITES), id),
        [raw::read::VERB, name, sequence] => {
            raw::read::serve(&raw::connection()?, claim(name, sequence, false))
                .map_err(|stop| raw::told(format_args!("read {name}: {stop}")))
        }
        ["media-watch", control] => media::watch(
            std::path::Path::new("/sys/class/block"),
            std::path::Path::new(control),
            std::path::Path::new(media::SOCKET),
        ),
        _ => Err(USAGE.into()),
    }
}

fn main() {
    if let Err(error) = run() {
        let _ = writeln!(std::io::stderr(), "td-disks: {error}");
        std::process::exit(1);
    }
}

/// What unsafe/td-disks.md says of the source.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::health_sys::{answered, command_block, gave_up, Disk};
    use std::fs;
    use std::path::Path;
    use std::time::Duration;
    use td_disks::health::{Ask, Ata, PATIENCE};

    const ENOTTY: i32 = 25;

    #[test]
    fn the_health_boundary_is_one_instruction_and_two_pinned_requests() {
        let raw = include_str!("health_sys.rs");
        let hash = raw.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        // Pins the entire boundary: any change to it is reviewed here and in
        // unsafe/td-disks.md.
        assert_eq!(hash, 0xfbffe0341ee103ea, "health_sys.rs changed: {hash:#x}");
        assert_eq!(raw.matches("unsafe {").count(), 1);
        assert_eq!(raw.matches("#[allow(unsafe_code)]").count(), 1);
        assert_eq!(raw.matches("asm!").count(), 1);
        assert_eq!(raw.matches("syscall3(").count(), 3);
        assert!(!raw.contains("nomem"));
        for pinned in [
            "const IOCTL: usize = 16;",
            "const NVME_IOCTL_ADMIN_CMD: usize = 0xc048_4e41;",
            "const SG_IO: usize = 0x2285;",
            "const NVME_GET_LOG_PAGE: u8 = 0x02;",
            "const NVME_HEALTH_LOG: u32 = 0x02 | 127 << 16;",
        ] {
            assert_eq!(raw.matches(pinned).count(), 1, "{pinned}");
        }
        // CHECK POWER MODE, SMART RETURN STATUS and SMART READ DATA: byte 14 is
        // the command, byte 4 its feature, and byte 2 lets data come in only.
        for (what, block) in [
            (Ata::Power, b"\x85\x06\x20\0\0\0\0\0\0\0\0\0\0\0\xe5\0"),
            (
                Ata::Status,
                b"\x85\x06\x20\0\xda\0\0\0\0\0\x4f\0\xc2\0\xb0\0",
            ),
            (
                Ata::Data,
                b"\x85\x08\x0e\0\xd0\0\x01\0\0\0\x4f\0\xc2\0\xb0\0",
            ),
        ] {
            assert_eq!(command_block(what), *block, "{what:?}");
        }
        let (main, _) = include_str!("main.rs").split_once("#[cfg(test)]").unwrap();
        assert_eq!(main.matches("health_sys").count(), 2, "the module, one use");
        assert!(!main.contains("allow(unsafe_code)"));
        assert!(include_str!("lib.rs").contains("#![forbid(unsafe_code)]"));
        let mut left = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = left.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    left.push(path);
                    continue;
                }
                let name = path.file_name().unwrap().to_str().unwrap();
                if matches!(name, "main.rs" | "health_sys.rs") {
                    continue;
                }
                let source = fs::read_to_string(&path).unwrap();
                assert!(!source.contains("health_sys"), "{name}");
                assert!(!source.contains("allow(unsafe_code)"), "{name}");
            }
        }
    }

    #[test]
    fn patience_ran_out_only_after_the_kernels_minute_without_an_answer() {
        assert!(!gave_up(Duration::ZERO));
        assert!(!gave_up(Duration::from_secs(PATIENCE - 2)));
        assert!(gave_up(Duration::from_secs(PATIENCE - 1)));
        // Registers that come back late are an answer, as a whole sector is.
        let described = |key| [0x72, key, 0, 0x1d, 0, 0, 0, 14, 9, 12];
        let fixed = |key| [0x70, 0, key, 0, 0x50, 0, 0, 10, 0, 0, 0, 0, 0, 0x1d];
        assert!(answered(Some(true), &[]));
        assert!(answered(None, &described(1)));
        assert!(answered(None, &fixed(1)));
        // What the kernel writes after a timeout is none.
        assert!(!answered(Some(false), &described(1)));
        assert!(!answered(None, &described(0xb)));
        assert!(!answered(None, &fixed(0xb)));
        assert!(!answered(None, &[]));
    }

    #[test]
    fn a_file_answers_neither_request() {
        let dir = td_fs::TempDir::new("td-disks-ask").unwrap();
        let path = dir.path().join("file");
        fs::write(&path, [7; 4096]).unwrap();
        let disk = Disk(fs::File::open(&path).unwrap());
        let refused = |error: std::io::Error| assert_eq!(error.raw_os_error(), Some(ENOTTY));
        refused(disk.nvme().unwrap_err());
        for what in [Ata::Power, Ata::Status, Ata::Data] {
            refused(disk.ata(what).err().unwrap());
        }
        assert_eq!(fs::read(&path).unwrap(), [7; 4096]);
    }
}
