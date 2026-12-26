//! Stage 2's hold on stage 1: the proof pipe, which only stage 1 can write.

use crate::allocation;
use std::io::{self, Read};

/// Ends this process, and with it the PID namespace, once stage 1 ended.
pub(crate) fn start_stage1_liveness_watcher() -> io::Result<()> {
    let name = allocation::string_in(&allocation::Alloc::UNLIMITED, "td-jail-stage1-liveness")
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    let watcher = std::thread::Builder::new().name(name).spawn(|| {
        wait_for_stage1_end(&mut io::stdin());
        std::process::exit(125);
    })?;
    drop(watcher);
    Ok(())
}

pub(crate) fn wait_for_stage1_end(reader: &mut impl Read) {
    let mut unexpected = [0_u8; 1];
    loop {
        match reader.read(&mut unexpected) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}
