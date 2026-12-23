//! The one program of the service bundle oracle's fixture bundles
//! (INTEGRATION.md, `native-boot-services`): the daemon, its readiness
//! probe and the forced shell of the service's SSH entry account. The
//! bundle's `share/variant` tells one build from another.

use std::io::{Error, Read, Result, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::ExitCode;
use std::{env, fs};

/// The variant whose daemon never comes up.
const BROKEN: &str = "broken";
/// The daemon's socket, in the manifest's runtime directory. It answers with
/// the variant, so the file a stopped daemon left behind answers nothing.
const SERVING: &str = "/run/td-probe/serving";
/// Every variant that ever served, in the manifest's state directory.
const SERVED: &str = "/var/opt/probe/state/data/served";

fn variant() -> Result<String> {
    // TREE/bin/service-probe, then TREE/bin, then TREE/share.
    let mut directory = env::current_exe()?;
    directory.pop();
    directory.set_file_name("share");
    env::set_current_dir(directory)?;
    fs::read_to_string("variant")
}

fn serve(variant: &str) -> Result<()> {
    if variant == BROKEN {
        return Err(Error::other("this build cannot start"));
    }
    let mut served = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(SERVED)?;
    served.seek(SeekFrom::End(0))?;
    write!(served, " {variant}")?;
    if fs::symlink_metadata(SERVING).is_ok() {
        fs::remove_file(SERVING)?;
    }
    let listener = UnixListener::bind(SERVING)?;
    println!("service-probe: serving {variant}");
    loop {
        let (mut client, _) = listener.accept()?;
        // One that hung up is no reason to stop.
        let _ = client.write_all(variant.as_bytes());
    }
}

fn serving() -> Result<String> {
    let mut variant = String::new();
    UnixStream::connect(SERVING)?.read_to_string(&mut variant)?;
    Ok(variant)
}

fn run() -> Result<()> {
    let variant = variant()?;
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("serve"), None, None) => serve(&variant),
        (Some("ready"), None, None) => {
            if serving()? == variant {
                Ok(())
            } else {
                Err(Error::other("another build is serving"))
            }
        }
        (Some("-c"), Some(words), None) => {
            let served = fs::read_to_string(SERVED)?;
            println!("service-probe {variant}: {words}; served{served}");
            Ok(())
        }
        _ => Err(Error::other("usage: service-probe serve|ready|-c WORDS")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("service-probe: {error}");
            ExitCode::FAILURE
        }
    }
}
