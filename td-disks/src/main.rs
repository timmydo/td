#![forbid(unsafe_code)]

use std::io::Write;
use td_disks::data::Data;
use td_disks::media;
use td_disks::raw;
use td_disks::runtime::{self, Places};
use td_disks::setting::{Change, Uuid};

const USAGE: &str = "usage: td-disks [status | add NAME UUID btrfs|ext4 [--exec] | remove NAME \
     | media [list | mount DEVICE | unmount NAME | eject NAME] | read DISK > FILE]";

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
    let status = std::process::Command::new("/bin/td-authd")
        .args(&args)
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("volume change did not complete".into())
    }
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
            let text = runtime::status(&places)?;
            std::io::stdout()
                .write_all(text.as_bytes())
                .map_err(|e| e.to_string())
        }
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
