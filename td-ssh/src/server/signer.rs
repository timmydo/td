//! Holds the host key after authentication and answers rekeys' signature
//! requests from the session, in the same jail as the worker. Rate limited,
//! because the oracle it exposes is only for rekeying (DESIGN.md section 4).

use super::credentials;
use super::ipc;
use super::jail;
use super::log;
use crate::error::{Error, Result};
use crate::keyfile::PrivateKey;
use crate::wire::{Reader, Wiped};
use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

const MIN_INTERVAL: Duration = Duration::from_secs(1);

pub fn main(drop_identity: bool) -> i32 {
    match run(drop_identity) {
        Ok(()) => 0,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => 0,
        Err(error) => {
            log::line(format_args!("td-sshd: signer: {error}"));
            1
        }
    }
}

fn run(drop_identity: bool) -> Result<()> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut key_pipe = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    // Closed by the process ending: see preauth.rs on std and the filter.
    let mut session =
        ManuallyDrop::new(File::from(std::io::stdout().as_fd().try_clone_to_owned()?));
    let status = credentials::open_status()?;
    let key = PrivateKey::read_signer(&admission, &mut key_pipe)?;
    drop(key_pipe);
    jail::enter(status, drop_identity).map_err(Error::refused)?;

    let host_blob = key.public().key.blob_in(&admission)?;
    let mut frame = Wiped::default();
    let mut field = Wiped::default();
    let mut last: Option<Instant> = None;
    loop {
        ipc::fill_frame(&admission, &mut *session, &mut frame)?;
        let mut reader = Reader::new(&frame);
        let hash = ipc::read_sign_hash(
            &admission,
            &mut reader,
            &mut *session,
            &host_blob,
            &mut field,
        )?;
        frame.clear();
        if let Some(wait) = last.and_then(|at| MIN_INTERVAL.checked_sub(at.elapsed())) {
            std::thread::sleep(wait);
        }
        last = Some(Instant::now());
        let signature = key.sign_blob_in(&admission, &hash)?;
        ipc::write_strings(&mut *session, None, &[&signature])?;
    }
}
